//! When a consultation is required: the application-enforced half of the
//! advisor.
//!
//! Telling a model to ask for advice is a request. This module is the part
//! that does not depend on the model agreeing: a [`Tracker`] watches the tool
//! calls of a task and, at the decision points the policy names, refuses the
//! next gated call until the advisor has been consulted.
//!
//! Everything here is deterministic. A gate opens or closes on counts, exit
//! statuses, file paths and fixed command patterns, never on a model's
//! reading of the situation, so the same sequence of tool calls always gets
//! the same decisions and the tests can state them exactly. That has a cost,
//! and the limits are worth being plain about:
//!
//! * **A shell command is classified by pattern.** [`analyze_shell`] knows the
//!   usual ways a command line deletes, rewrites or publishes, and the usual
//!   ways it edits files. A script that does the same through `python -c`, a
//!   Makefile target or a program this file has never heard of is not
//!   recognized. The gate is a tripwire for the common cases, not a sandbox;
//!   the sandbox and approval rules GoshCoder already has are unaffected by
//!   it and are never relaxed by it.
//! * **"Subsystem" is a path heuristic** ([`subsystem_of`]): a top-level
//!   directory, or the directory under a container such as `src/` or
//!   `packages/`.
//! * **Whether a change is architecturally significant is not detected at
//!   all.** That trigger only changes what the primary model is told.
//! * **Freshness is conservative, not precise.** Any recorded change to the
//!   workspace's files makes every earlier check and review stale: nothing
//!   here knows which test covers which file, and guessing would let a stale
//!   result stand. A change made by a command this module does not recognize
//!   as changing files is only seen when the session compares the tree's
//!   state (see [`Tracker::workspace_changed`]).
//! * **A justification is checked for existence, not for merit.** When the
//!   primary model sets a recommendation aside, [`Tracker::respond`] refuses
//!   an empty reason. Whether the reason is right is for the user, who is
//!   shown it, and for the advisor, which is shown it next time.
//!
//! The tracker never sends anything and holds no credentials. The session
//! wiring in [`crate::advisor_runtime`] calls it around tool executions and
//! consultations.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::advisor::{
    ArbitrationOutcome, ArbitrationVerdict, Category, GATE_PREFIX, RESPONSE_TOOL_NAME, Rules,
    Stance, Status, TOOL_NAME,
};
use crate::mission::{BlockerKind, SettledFailure, VerificationBlocker};

/// Blocked calls in a row, with no consultation between them, before the run
/// is paused for the user. A model that keeps retrying a gated call is not
/// going to be talked out of it by an eleventh refusal.
pub const MAX_BLOCKS_IN_A_ROW: u32 = 6;

/// How many times a primary is sent back to bring its evidence up to date
/// (rerun a check that ran before the last change, wait for one still
/// running) before the review it was sent back for is left to the user.
pub const MAX_EVIDENCE_RETRIES: u32 = 3;

/// Upper bound on per-task maps/sets so extended 100+ iteration sessions keep
/// bounded memory.
pub(crate) const MAX_TRACKED_KEYS: usize = 256;

const WRITE_TOOL: &str = "write";
const EDIT_TOOL: &str = "edit";
const SHELL_TOOL: &str = "bash";
const SUBMIT_PLAN_TOOL: &str = crate::plannotator::SUBMIT_TOOL_NAME;
const RALPH_DONE_TOOL: &str = crate::ralph::DONE_TOOL_NAME;

// ---------------------------------------------------------------------------
// Gates

/// A decision point at which the policy requires a consultation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Gate {
    HighRisk,
    Debugging,
    Regression,
    Planning,
    MultiSubsystem,
    StageCheckpoint,
    PlanReview,
    RalphCheckpoint,
    FinalReview,
    /// The user asked, in their prompt, for the advisor to be consulted.
    UserRequest,
    /// The advisor answered `revise` or `escalate` and that has not been
    /// answered. Unlike the others, it is not settled by another
    /// consultation alone: see [`Tracker::respond`].
    Objection,
}

impl Gate {
    pub const fn key(self) -> &'static str {
        match self {
            Self::HighRisk => "high_risk",
            Self::Debugging => "debugging",
            Self::Regression => "regression",
            Self::Planning => "planning",
            Self::MultiSubsystem => "multi_subsystem",
            Self::StageCheckpoint => "stage_checkpoint",
            Self::PlanReview => "plan_review",
            Self::RalphCheckpoint => "ralph_checkpoint",
            Self::FinalReview => "final_review",
            Self::UserRequest => "user_request",
            Self::Objection => "objection",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::HighRisk => "High-risk operation",
            Self::Debugging => "Repeated failures",
            Self::Regression => "Regression",
            Self::Planning => "Planning",
            Self::MultiSubsystem => "Multiple subsystems",
            Self::StageCheckpoint => "Stage checkpoint",
            Self::PlanReview => "Plan review",
            Self::RalphCheckpoint => "Ralph checkpoint",
            Self::FinalReview => "Final review",
            Self::UserRequest => "Requested by the user",
            Self::Objection => "Advisor's objection",
        }
    }

    /// The consultation category that fits the gate.
    pub const fn category(self) -> Category {
        match self {
            Self::HighRisk => Category::RiskAssessment,
            Self::Debugging | Self::Regression | Self::RalphCheckpoint => Category::Debugging,
            Self::Planning | Self::PlanReview | Self::UserRequest | Self::Objection => {
                Category::Planning
            }
            Self::MultiSubsystem => Category::Architecture,
            Self::StageCheckpoint => Category::CodeReview,
            Self::FinalReview => Category::FinalVerification,
        }
    }

    /// Whether the gate holds a tool call back, as opposed to asking for one
    /// more turn at the end of a run.
    const fn blocks_tools(self) -> bool {
        !matches!(self, Self::FinalReview | Self::UserRequest)
    }
}

/// What the tracker decided about a tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    Allow,
    /// The call is refused; the model can consult and try again.
    Block {
        gates: Vec<Gate>,
        message: String,
    },
    /// The call is refused and the run should stop for the user: a required
    /// consultation cannot be had.
    Pause {
        message: String,
    },
}

/// How many consultations the primary model may cause. A two-step
/// independent review is one consultation, and two requests to the provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub per_task: u32,
    pub per_session: u32,
    /// `revise` verdicts in a row before the exchange stops for the user.
    pub revision_rounds: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_task: 8,
            per_session: 40,
            revision_rounds: 3,
        }
    }
}

/// How many independent arbitrations a task or session may consume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArbitrationLimits {
    pub per_task: u32,
    pub per_session: u32,
    pub max_attempts_per_dispute: u32,
}

impl Default for ArbitrationLimits {
    fn default() -> Self {
        Self {
            per_task: 5,
            per_session: 10,
            max_attempts_per_dispute: 1,
        }
    }
}

/// Classification of a genuine disagreement eligible for independent
/// arbitration (as distinct from productive corrective work).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisputeKind {
    /// Repeated revisions occurred without meaningful workspace or check progress.
    StalledRevisions,
    /// The advisor repeated substantially the same objection despite edits.
    RepeatedObjection,
    /// The executor explicitly rejected or partially set aside advisory guidance
    /// and the advisor continued to object.
    ExplicitRejection,
    /// Unresolved engineering decision or bounded revision ceiling reached.
    TechnicalDeadlock,
}

impl DisputeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StalledRevisions => "stalled-revisions",
            Self::RepeatedObjection => "repeated-objection",
            Self::ExplicitRejection => "explicit-rejection",
            Self::TechnicalDeadlock => "technical-deadlock",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::StalledRevisions => "repeated revisions without meaningful progress",
            Self::RepeatedObjection => "repeated advisor objection on the same defect",
            Self::ExplicitRejection => "executor rejected advisor guidance",
            Self::TechnicalDeadlock => "unresolved engineering deadlock",
        }
    }
}

/// Explicit 8-way classification of bounded review-cycle progress (Section 13).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewProgressClassification {
    /// Executor made real code/check progress and advisor raised a distinct new concern.
    SubstantiveProgressWithNewEvidence,
    /// Advisor repeated an objection that the executor has not yet addressed.
    UnaddressedRepeatedObjections,
    /// Advisor repeated an objection despite workspace/evidence updates addressing it.
    AlreadyAddressedRepeatedObjections,
    /// Genuine technical disagreement eligible for authorized independent arbitration.
    GenuineTechnicalDisagreement,
    /// Required verification or concrete evidence is missing (NOT arbitrable).
    MissingEvidence,
    /// Advisor/provider unavailable or timed out (NOT arbitrable).
    ProviderUnavailable,
    /// Advisor feedback was not delivered completely to the executor (NOT arbitrable).
    FeedbackDeliveryFailure,
    /// Review protocol or structured format failure (NOT arbitrable).
    ReviewProtocolFailure,
}

impl ReviewProgressClassification {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubstantiveProgressWithNewEvidence => "substantive-progress-with-new-evidence",
            Self::UnaddressedRepeatedObjections => "unaddressed-repeated-objections",
            Self::AlreadyAddressedRepeatedObjections => "already-addressed-repeated-objections",
            Self::GenuineTechnicalDisagreement => "genuine-technical-disagreement",
            Self::MissingEvidence => "missing-evidence",
            Self::ProviderUnavailable => "provider-unavailable",
            Self::FeedbackDeliveryFailure => "feedback-delivery-failure",
            Self::ReviewProtocolFailure => "review-protocol-failure",
        }
    }

    /// True ONLY for genuine technical disagreements where an independent
    /// arbitrator may legitimately resolve the standoff.
    pub const fn is_arbitrable(self) -> bool {
        matches!(
            self,
            Self::GenuineTechnicalDisagreement | Self::AlreadyAddressedRepeatedObjections
        )
    }
}

/// Why a standoff or objection cannot be submitted to the arbitrator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NonArbitrableReason {
    Disabled,
    BackgroundPending(String),
    EscalatedToUser,
    HighRiskApprovalRequired,
    BudgetPerTask(u32),
    BudgetPerSession(u32),
    DuplicateDispute(u64),
    SubstituteAdvisorConflict(String),
    NonTechnicalBlock(ReviewProgressClassification),
}

impl NonArbitrableReason {
    pub fn message(&self) -> String {
        match self {
            Self::Disabled => "independent arbitration is disabled".to_owned(),
            Self::BackgroundPending(sig) => format!(
                "background check `{sig}` is still running; wait for confirmed test results before arbitrating"
            ),
            Self::EscalatedToUser => {
                "the advisor escalated this decision directly to the user; an arbitrator cannot override human escalation"
                    .to_owned()
            }
            Self::HighRiskApprovalRequired => {
                "a high-risk operation requires explicit approval; an arbitrator cannot waive high-risk approval requirements"
                    .to_owned()
            }
            Self::NonTechnicalBlock(kind) => format!(
                "standoff is caused by `{}` rather than a genuine technical deadlock; arbitration cannot bypass missing evidence, provider failures, or protocol/delivery errors",
                kind.as_str()
            ),
            Self::BudgetPerTask(limit) => {
                format!("the limit of {limit} arbitrations for one task has been reached")
            }
            Self::BudgetPerSession(limit) => {
                format!("the limit of {limit} arbitrations for this session has been reached")
            }
            Self::DuplicateDispute(prior) => format!(
                "this identical dispute on unchanged evidence was already arbitrated in #{prior}"
            ),
            Self::SubstituteAdvisorConflict(target) => format!(
                "cannot invoke arbitrator {target} because it acted as a substitute advisor for this disputed verdict (a substitute advisor may not arbitrate its own verdict)"
            ),
        }
    }
}

/// Persisted record of a resolved/attempted dispute bound to its requirements,
/// workspace state, objections and evidence stamp.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisputeRecord {
    pub arbitration: u64,
    pub dispute_key: String,
    pub evidence_stamp: String,
    pub outcome: ArbitrationOutcome,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrective_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_verification: Vec<String>,
}

/// How an arbitration verdict updates the advisory state machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ArbitrationEffect {
    /// Dispute resolved and no failed/stale/pending checks block proceeding.
    ResolvedProceed {
        summary: String,
        required_verification: Vec<String>,
    },
    /// Dispute resolved within authorized scope; standoff lifted so executor
    /// can implement corrective actions or run required verification, and
    /// Ralph continues automatically.
    ContinueWork {
        summary: String,
        corrective_actions: Vec<String>,
        required_verification: Vec<String>,
        requires_fresh_review: bool,
    },
    /// Arbitrator escalated, returned an invalid verdict, requested human
    /// authorization, or a safety boundary refused to waive verification/approval.
    PauseForUser { reason: String },
}

/// Durable policy state reconstructed when reopening a saved session.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestoredState {
    pub session_requests: u32,
    pub task_requests: u32,
    pub consultations: u32,
    pub rounds: u32,
    pub revise_total: u32,
    pub standoff: bool,
    pub paused: Option<String>,
    pub objection: Option<Objection>,
    pub overrides: u32,
    pub session_arbitrations: u32,
    pub task_arbitrations: u32,
    pub disputes: Vec<DisputeRecord>,
    /// Advisor identities that participated in the current revision streak,
    /// restored across restarts so a substitute advisor cannot arbitrate its
    /// own disputed verdict after reopening the session.
    pub streak_advisors: BTreeSet<String>,
    pub streak_substituted_by_arbitrator: bool,
}

/// Which request limit was reached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitHit {
    PerTask(u32),
    PerSession(u32),
    /// The two models went this many revision rounds without agreeing.
    Revisions(u32),
}

impl LimitHit {
    pub fn message(self) -> String {
        match self {
            Self::PerTask(limit) => {
                format!("the limit of {limit} advisor consultations for one task has been reached")
            }
            Self::PerSession(limit) => {
                format!(
                    "the limit of {limit} advisor consultations for this session has been reached"
                )
            }
            Self::Revisions(rounds) => format!(
                "the advisor and the primary model went {rounds} revision rounds without agreeing, and the decision is with the user"
            ),
        }
    }
}

/// Where a task is, for display.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Planning,
    Implementing,
    Debugging,
    Reviewed,
    /// A gate is waiting on a consultation.
    AwaitingAdvice,
    Paused,
}

impl Phase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Planning => "planning",
            Self::Implementing => "implementing",
            Self::Debugging => "debugging",
            Self::Reviewed => "reviewed",
            Self::AwaitingAdvice => "waiting on the advisor",
            Self::Paused => "paused for you",
        }
    }
}

/// The tracker's state, for the status display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub task: u64,
    pub phase: Phase,
    /// File-changing calls in the task.
    pub changes: u32,
    pub consultations: u32,
    pub task_requests: u32,
    pub session_requests: u32,
    pub limits: Limits,
    /// The longest current run of failures of one command.
    pub failure_streak: u32,
    /// Gates waiting on a consultation, with the recorded reason.
    pub waiting: Vec<(Gate, String)>,
    pub paused: Option<String>,
    pub final_review_due: bool,
    pub last_status: Option<Status>,
    pub overrides: u32,
    /// A `revise` or `escalate` the primary model has not answered.
    pub objection: Option<Objection>,
    /// `revise` verdicts in a row.
    pub rounds: u32,
    /// The revision limit was reached and the decision is with the user.
    pub standoff: bool,
    /// The last review, and whether the workspace is still as it reviewed.
    pub review: Option<Review>,
    /// Whether every check GoshCoder watched ran before the latest change.
    pub checks_stale: bool,
    /// Independent arbitrations used in this task.
    pub arbitrations_task: u32,
    /// Independent arbitrations used in this session.
    pub arbitrations_session: u32,
    /// Configured arbitration budgets.
    pub arbitration_limits: ArbitrationLimits,
    /// Classification of the most recent dispute, if any.
    pub last_dispute: Option<DisputeKind>,
}

/// What a consultation is needed for when a run is about to end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Need {
    /// The user asked for the advisor and it has not been consulted.
    UserRequest,
    /// The advisor asked for changes and has not been answered.
    Objection,
    /// Files changed and the work has had no review that still covers it.
    FinalReview,
}

/// The advisor's answer to one consultation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Verdict {
    /// The consultation's number in the session's advisory history.
    pub consultation: u64,
    pub category: Category,
    pub status: Status,
    pub summary: String,
    /// The user asked (`/advisor consult`), not the primary model.
    pub by_user: bool,
}

/// A recommendation of `revise` or `escalate` that has not been answered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Objection {
    pub consultation: u64,
    pub status: Status,
    pub summary: String,
    /// Given at the planning checkpoint: adopting it means putting the
    /// corrected plan to the advisor again.
    pub checkpoint: bool,
    /// The primary model recorded that it adopts the recommendation; the
    /// corrected plan has not been reviewed yet.
    pub adopted: bool,
    nudged: bool,
}

impl Objection {
    pub fn new(consultation: u64, status: Status, summary: &str, checkpoint: bool) -> Self {
        Self {
            consultation,
            status,
            summary: summary.to_owned(),
            checkpoint,
            adopted: false,
            nudged: false,
        }
    }
}

/// What recording a response to an objection settled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Answered {
    pub consultation: u64,
    pub status: Status,
    /// False when the corrected plan still has to go back to the advisor.
    pub settled: bool,
}

/// The last review of the task's work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Review {
    pub consultation: u64,
    /// The review did not ask for changes.
    pub passed: bool,
    /// No file has changed since.
    pub current: bool,
}

/// How a command GoshCoder watched last ended.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Check {
    passed: bool,
    /// Failures in a row, when it is failing.
    streak: u32,
    /// The workspace epoch it last ran at.
    epoch: u64,
    /// The order it last ran in, so the report reads newest first.
    order: u32,
    /// Whether it only looks (a test, a build, a lint) as opposed to also
    /// rewriting files (a formatter, a fixer). Only the first kind says
    /// anything about whether the work is verified.
    verifies: bool,
    /// Whether the exit status it was judged by was its own. It was not
    /// when its output was piped on, or other commands of the line ran
    /// after it whatever it did: then all that is known of a run that did
    /// not fail is that nothing in its output said it had.
    reliable: bool,
    /// When it last ran.
    at_ms: i64,
    /// It failed because the shell did not find a program, so nothing ran
    /// that could say anything about the work.
    not_started: bool,
}

/// What a consultation settled.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Resolution {
    pub cleared: Vec<Gate>,
    /// Gates still waiting, with why the consultation did not clear them.
    pub remaining: Vec<(Gate, String)>,
    /// The objection this verdict raised, if it was not `proceed`.
    pub objection: Option<Objection>,
    /// Set when this verdict was the one that reached the revision limit:
    /// how many rounds it took.
    pub standoff: Option<u32>,
    /// Why the standoff occurred, when `standoff` is `Some`.
    pub dispute_kind: Option<DisputeKind>,
}

/// The fewest words that count as saying what is being changed.
const MIN_ADOPTION_WORDS: usize = 4;
/// The fewest words that count as a justification for setting advice aside.
/// Whether the reason is a good one is for the user and the advisor to
/// judge; a program can only refuse an empty one.
const MIN_JUSTIFICATION_WORDS: usize = 10;

// ---------------------------------------------------------------------------
// Shell command analysis

/// Why an operation is treated as high-risk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Risk {
    /// A stable identifier for the kind of operation.
    pub kind: &'static str,
    /// What it does, for the gate's message.
    pub what: &'static str,
}

/// What [`analyze_shell`] could tell about a command line.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Shell {
    /// Whether it changes files in a way this module recognizes.
    pub mutating: bool,
    pub risk: Option<Risk>,
    /// The commands whose outcome is worth following across runs, such as
    /// `cargo test`. `None` for a line of nothing but look-ups.
    pub signature: Option<String>,
    /// Whether a zero exit status means those commands succeeded. It does
    /// not when their output is piped into something else.
    pub exit_reliable: bool,
    /// Whether every command worth following was put in the background
    /// (`&`, `Start-Process`, `Start-Job`, `start`): the line returns at
    /// once, and its exit status and output say nothing about how any of
    /// them ended.
    pub detached: bool,
    /// The files it writes that are named on the line: where its output is
    /// redirected, what it copies to, creates, moves or removes. Devices
    /// and temporary files are left out.
    pub writes: Vec<String>,
    /// Whether it also changes files that are not named on the line (a
    /// formatter, `git checkout`, an archive unpacked): then `writes` is
    /// not all of it.
    pub opaque: bool,
}

/// How a simple command is joined to the one after it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Join {
    /// Nothing follows.
    #[default]
    End,
    /// `&&`: the next runs only if this one succeeded.
    And,
    /// `||`: the next runs only if this one failed.
    Or,
    /// `;`, a new line, a bracket: the next runs whatever this one did.
    Then,
    /// `|`.
    Pipe,
    /// `&`: this one goes on running behind the line.
    Background,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Segment {
    words: Vec<String>,
    /// For each word, whether it began with a quotation mark.
    quoted: Vec<bool>,
    /// Files the command's output is redirected into.
    redirects: Vec<String>,
    /// Whether its output is piped into the next command.
    piped: bool,
    /// Whether it reads the previous command's output.
    fed: bool,
    /// Whether it was put in the background with `&`.
    detached: bool,
    /// Whether a word ended immediately in `(`, as a method call does (`$_.Delete()`).
    invokes: bool,
    join: Join,
}

/// Whether a character can begin a part of a file's path.
fn begins_path_part(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '*' | '~' | '%')
}

/// The verbs of PowerShell commands that look something up, pass it on or
/// say it, and those that change something. A command named with one of
/// them (`Get-Content`, `Copy-Item`) is PowerShell's.
const POWERSHELL_VERBS: &[&str] = &[
    "get",
    "select",
    "where",
    "sort",
    "measure",
    "format",
    "write",
    "out",
    "convertto",
    "convertfrom",
    "compare",
    "group",
    "resolve",
    "split",
    "join",
    "wait",
    "receive",
    "read",
    "find",
    "show",
    "foreach",
    "tee",
    "push",
    "pop",
    "import",
    "set",
    "add",
    "new",
    "remove",
    "copy",
    "move",
    "rename",
    "clear",
    "export",
    "expand",
    "compress",
    "stop",
    "start",
    "test",
    "invoke",
];

/// The verb of a name shaped like a PowerShell command's, `Verb-Noun`.
fn powershell_verb(program: &str) -> Option<&str> {
    let (verb, noun) = program.split_once('-')?;
    (POWERSHELL_VERBS.contains(&verb)
        && !noun.is_empty()
        && noun.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then_some(verb)
}

/// Whether a command line is written for a Windows shell, PowerShell or
/// `cmd`, as far as its words say: it names a PowerShell command, reads the
/// environment as PowerShell or `cmd` does, or gives a path with a drive.
/// It decides one thing only, what a backslash before a space or at the
/// end of a word is: there a POSIX shell escapes, and Windows ends a path.
fn written_for_windows(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    lower.contains("$env:")
        || lower.contains("$lastexitcode")
        || lower.contains("-erroraction")
        || lower
            .split(|character: char| {
                !(character.is_ascii_alphanumeric() || matches!(character, '-' | ':' | '\\' | '%'))
            })
            .any(|word| {
                powershell_verb(word).is_some()
                    || (word.len() > 2
                        && word.as_bytes()[0].is_ascii_alphabetic()
                        && word[1..].starts_with(":\\"))
                    || (word.len() > 2 && word.starts_with('%') && word.ends_with('%'))
            })
}

/// Splits a command line into simple commands.
///
/// This is a reading aid, not a shell: it understands quoting, the command
/// separators, redirections, comments and here-documents (whose bodies are
/// data, not commands), and nothing about expansion.
///
/// The line may be a POSIX shell's, PowerShell's or `cmd`'s, and is not
/// said to be any of them. What differs is the backslash: a POSIX shell
/// escapes the next character with it, Windows separates the parts of a
/// path with it. Inside a word and before what a file name is made of, it
/// is read as a separator and written `/`, so that `build\out\run.log` is
/// the same file as `build/out/run.log`; elsewhere it escapes, unless the
/// line is plainly written for Windows ([`written_for_windows`]).
fn segments(command: &str) -> Vec<Segment> {
    segments_at(command, 0)
}

fn segments_at(command: &str, depth: usize) -> Vec<Segment> {
    struct Lexer {
        out: Vec<Segment>,
        current: Segment,
        word: String,
        in_word: bool,
        /// Whether the word being read began with a quotation mark.
        word_quoted: bool,
        redirect_next: bool,
        skip_next: bool,
        heredoc_next: Option<bool>,
        heredocs: Vec<(String, bool)>,
        /// Inside a command substitution written with backticks.
        substitution: bool,
        /// Command substitutions found inside double quotes on this segment.
        embedded: Vec<String>,
        /// Open unquoted script-block braces (`{ … }`).
        block_depth: usize,
        /// Where in `out` each open `( … )` began.
        groups: Vec<usize>,
        /// Where the last closed `( … )` began and ended in `out`.
        last_group: Option<(usize, usize)>,
        depth: usize,
    }
    impl Lexer {
        fn begin_word(&mut self, quoted: bool) {
            if !self.in_word {
                self.in_word = true;
                self.word_quoted = quoted;
            }
        }

        fn flush_word(&mut self) {
            if !self.in_word {
                return;
            }
            let word = std::mem::take(&mut self.word);
            self.in_word = false;
            if let Some(strip) = self.heredoc_next.take() {
                self.heredocs.push((word, strip));
            } else if self.skip_next {
                self.skip_next = false;
            } else if self.redirect_next {
                self.redirect_next = false;
                self.current.redirects.push(word);
            } else {
                self.current.words.push(word);
                self.current.quoted.push(self.word_quoted);
            }
        }

        fn flush_segment(&mut self, join: Join) {
            self.flush_word();
            self.redirect_next = false;
            self.skip_next = false;
            let piped = join == Join::Pipe;
            let mut finished = std::mem::take(&mut self.current);
            let has_finished = !finished.words.is_empty() || !finished.redirects.is_empty();
            // Command substitutions inside double quotes ran before the
            // outer command, whose exit status masks theirs.
            if !self.embedded.is_empty() && self.depth < 3 {
                for script in std::mem::take(&mut self.embedded) {
                    let mut inner = segments_at(&script, self.depth + 1);
                    if has_finished
                        && let Some(last) = inner.last_mut()
                        && last.join == Join::End
                    {
                        last.join = Join::Then;
                    }
                    self.out.extend(inner);
                }
            }
            if has_finished {
                finished.piped = piped;
                finished.join = join;
                self.out.push(finished);
            }
            self.current.fed = piped;
        }

        /// Drops a file-descriptor number written directly before a
        /// redirection (`2>`, and PowerShell's `*>` for every stream),
        /// which is not an argument.
        fn before_redirect(&mut self) {
            if self.in_word
                && (self.word.bytes().all(|byte| byte.is_ascii_digit()) || self.word == "*")
            {
                self.word.clear();
                self.in_word = false;
            } else {
                self.flush_word();
            }
        }
    }

    let windows = written_for_windows(command);
    let chars = command.chars().collect::<Vec<_>>();
    let at = |index: usize| chars.get(index).copied();
    let mut lexer = Lexer {
        out: Vec::new(),
        current: Segment::default(),
        word: String::new(),
        in_word: false,
        word_quoted: false,
        redirect_next: false,
        skip_next: false,
        heredoc_next: None,
        heredocs: Vec::new(),
        substitution: false,
        embedded: Vec::new(),
        block_depth: 0,
        groups: Vec::new(),
        last_group: None,
        depth,
    };
    let mut index = 0;
    while let Some(character) = at(index) {
        match character {
            '\\' => match at(index + 1) {
                // Between the parts of a Windows path.
                Some(next) if lexer.in_word && begins_path_part(next) => {
                    lexer.word.push('/');
                    index += 1;
                }
                // `\\server\share`, at the start of a word.
                Some('\\') if !lexer.in_word && at(index + 2).is_some_and(begins_path_part) => {
                    lexer.begin_word(false);
                    lexer.word.push_str("//");
                    index += 2;
                }
                Some('\n') => index += 2,
                // A path that ends in its separator (`build\`), where the
                // line is written for Windows.
                Some(next)
                    if windows
                        && lexer.in_word
                        && (next.is_whitespace() || matches!(next, '"' | '\'' | ';' | '|')) =>
                {
                    lexer.word.push('/');
                    index += 1;
                }
                Some(next) => {
                    lexer.begin_word(false);
                    lexer.word.push(next);
                    index += 2;
                }
                None => {
                    if windows && lexer.in_word {
                        lexer.word.push('/');
                    }
                    index += 1;
                }
            },
            '\'' => {
                lexer.begin_word(true);
                index += 1;
                while let Some(inner) = at(index) {
                    index += 1;
                    if inner == '\'' {
                        break;
                    }
                    // Nothing is escaped in single quotes: a backslash
                    // before part of a name is a path's.
                    if inner == '\\' && at(index).is_some_and(begins_path_part) {
                        lexer.word.push('/');
                        continue;
                    }
                    lexer.word.push(inner);
                }
            }
            '"' => {
                lexer.begin_word(true);
                index += 1;
                while let Some(inner) = at(index) {
                    index += 1;
                    if inner == '"' {
                        break;
                    }
                    if inner == '\\'
                        && let Some(escaped) = at(index)
                    {
                        // In double quotes a POSIX shell escapes only what
                        // would otherwise mean something there.
                        if matches!(escaped, '"' | '\\' | '$' | '`') {
                            lexer.word.push(escaped);
                            index += 1;
                        } else if escaped == '\n' {
                            index += 1;
                        } else if begins_path_part(escaped) {
                            lexer.word.push('/');
                        } else {
                            lexer.word.push('\\');
                        }
                        continue;
                    }
                    // `$(…)` inside double quotes runs the command inside
                    // (both POSIX shells and PowerShell subexpressions).
                    // Arithmetic `$((…))` runs nothing unless it nests one.
                    if inner == '$' && at(index) == Some('(') {
                        index += 1;
                        let arithmetic = at(index) == Some('(');
                        let mut paren_depth = 1_usize;
                        let mut sub = String::new();
                        let mut in_single = false;
                        let mut in_double = false;
                        while let Some(ch) = at(index) {
                            index += 1;
                            if in_single {
                                if ch == '\'' {
                                    in_single = false;
                                }
                                sub.push(ch);
                                continue;
                            }
                            if ch == '\\'
                                && let Some(next) = at(index)
                            {
                                sub.push(ch);
                                sub.push(next);
                                index += 1;
                                continue;
                            }
                            if in_double {
                                if ch == '"' {
                                    in_double = false;
                                }
                                sub.push(ch);
                                continue;
                            }
                            match ch {
                                '\'' => {
                                    in_single = true;
                                    sub.push(ch);
                                }
                                '"' => {
                                    in_double = true;
                                    sub.push(ch);
                                }
                                '(' => {
                                    paren_depth += 1;
                                    sub.push(ch);
                                }
                                ')' => {
                                    paren_depth -= 1;
                                    if paren_depth == 0 {
                                        break;
                                    }
                                    sub.push(ch);
                                }
                                _ => sub.push(ch),
                            }
                        }
                        lexer.word.push_str("$(");
                        lexer.word.push_str(&sub);
                        lexer.word.push(')');
                        if !arithmetic || sub.contains("$(") || sub.contains('`') {
                            lexer.embedded.push(sub);
                        }
                        continue;
                    }
                    // `` `…` `` inside POSIX double quotes runs the command.
                    if inner == '`' && !windows {
                        let mut sub = String::new();
                        while let Some(ch) = at(index) {
                            index += 1;
                            if ch == '`' {
                                break;
                            }
                            if ch == '\\'
                                && let Some(next) = at(index)
                                && matches!(next, '$' | '`' | '\\' | '"')
                            {
                                sub.push(next);
                                index += 1;
                                continue;
                            }
                            sub.push(ch);
                        }
                        lexer.word.push('`');
                        lexer.word.push_str(&sub);
                        lexer.word.push('`');
                        if !sub.trim().is_empty() {
                            lexer.embedded.push(sub);
                        }
                        continue;
                    }
                    lexer.word.push(inner);
                }
            }
            '#' if !lexer.in_word => {
                while at(index).is_some_and(|inner| inner != '\n') {
                    index += 1;
                }
            }
            ' ' | '\t' | '\r' => {
                lexer.flush_word();
                index += 1;
            }
            '\n' => {
                lexer.flush_segment(Join::Then);
                index += 1;
                for (delimiter, strip_tabs) in std::mem::take(&mut lexer.heredocs) {
                    while index < chars.len() {
                        let end = chars[index..]
                            .iter()
                            .position(|inner| *inner == '\n')
                            .map_or(chars.len(), |offset| index + offset);
                        let line = chars[index..end].iter().collect::<String>();
                        index = (end + 1).min(chars.len());
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if line.trim_end_matches('\r') == delimiter {
                            break;
                        }
                    }
                }
            }
            ';' => {
                lexer.flush_segment(Join::Then);
                index += 1;
            }
            '{' if (!lexer.in_word && at(index + 1) != Some('}'))
                || (lexer.in_word && matches!(lexer.word.chars().last(), Some('=' | '@'))) =>
            {
                lexer.flush_word();
                lexer.begin_word(false);
                lexer.word.push('{');
                lexer.flush_word();
                lexer.block_depth += 1;
                index += 1;
            }
            '}' if lexer.block_depth > 0 => {
                lexer.flush_word();
                lexer.begin_word(false);
                lexer.word.push('}');
                lexer.flush_word();
                lexer.block_depth -= 1;
                index += 1;
            }
            '&' => match at(index + 1) {
                Some('&') => {
                    lexer.flush_segment(Join::And);
                    index += 2;
                }
                Some('>') => {
                    lexer.flush_word();
                    lexer.redirect_next = true;
                    index += 2;
                    if at(index) == Some('>') {
                        index += 1;
                    }
                }
                _ => {
                    // `command &`: it goes on running behind the line. (At
                    // the start of a command it is PowerShell's call
                    // operator, and nothing is before it to put there.)
                    let before = lexer.out.len();
                    lexer.flush_segment(Join::Background);
                    let mut start = if lexer.out.len() > before {
                        Some(before)
                    } else {
                        // `( … ) &`: the group went before the sign.
                        lexer
                            .last_group
                            .filter(|(start, end)| *end == before && start < end)
                            .map(|(start, _)| start)
                    };
                    // The shell puts the whole `a && b | c` list there and
                    // reports success at once, whatever becomes of it.
                    while let Some(at) = start.filter(|at| {
                        *at > 0
                            && matches!(lexer.out[*at - 1].join, Join::And | Join::Or | Join::Pipe)
                    }) {
                        start = Some(at - 1);
                    }
                    if let Some(start) = start {
                        for segment in &mut lexer.out[start..] {
                            segment.detached = true;
                        }
                    }
                    index += 1;
                }
            },
            '|' => {
                if at(index + 1) == Some('|') {
                    lexer.flush_segment(Join::Or);
                    index += 2;
                } else {
                    lexer.flush_segment(Join::Pipe);
                    index += 1;
                    if at(index) == Some('&') {
                        index += 1;
                    }
                }
            }
            // PowerShell carries a line on with a backtick at its end. A
            // command substitution's closing backtick may stand there too.
            '`' if !lexer.substitution
                && (at(index + 1) == Some('\n')
                    || (at(index + 1) == Some('\r') && at(index + 2) == Some('\n'))) =>
            {
                lexer.flush_word();
                index += if at(index + 1) == Some('\r') { 3 } else { 2 };
            }
            '`' => {
                lexer.substitution = !lexer.substitution;
                lexer.flush_segment(Join::Then);
                index += 1;
            }
            // Unquoted `$(…)` command substitution (POSIX shell and PowerShell
            // subexpression): keep the substitution attached to the enclosing
            // segment/word (e.g. `[ $(find ... | wc -l) = 0 ]`) so trailing
            // test/comparison tokens (`= 0 ]`) are never orphaned into a
            // separate command segment, while still analyzing the inner script
            // via `embedded`.
            '$' if at(index + 1) == Some('(') => {
                lexer.begin_word(false);
                index += 2;
                let arithmetic = at(index) == Some('(');
                let mut paren_depth = 1_usize;
                let mut sub = String::new();
                let mut in_single = false;
                let mut in_double = false;
                while let Some(ch) = at(index) {
                    index += 1;
                    if in_single {
                        if ch == '\'' {
                            in_single = false;
                        }
                        sub.push(ch);
                        continue;
                    }
                    if ch == '\\'
                        && let Some(next) = at(index)
                    {
                        sub.push(ch);
                        sub.push(next);
                        index += 1;
                        continue;
                    }
                    if in_double {
                        if ch == '"' {
                            in_double = false;
                        }
                        sub.push(ch);
                        continue;
                    }
                    match ch {
                        '\'' => {
                            in_single = true;
                            sub.push(ch);
                        }
                        '"' => {
                            in_double = true;
                            sub.push(ch);
                        }
                        '(' => {
                            paren_depth += 1;
                            sub.push(ch);
                        }
                        ')' => {
                            paren_depth -= 1;
                            if paren_depth == 0 {
                                break;
                            }
                            sub.push(ch);
                        }
                        _ => sub.push(ch),
                    }
                }
                lexer.word.push_str("$(");
                lexer.word.push_str(&sub);
                lexer.word.push(')');
                if !arithmetic || sub.contains("$(") || sub.contains('`') {
                    lexer.embedded.push(sub);
                }
            }
            '(' => {
                // `$_.Delete()` / `[File]::Delete(...)`: a word directly
                // before `(` (other than `$(`) invokes a method or function.
                if lexer.in_word && !lexer.word.ends_with('$') {
                    lexer.current.invokes = true;
                }
                lexer.flush_segment(Join::Then);
                lexer.groups.push(lexer.out.len());
                index += 1;
            }
            ')' => {
                lexer.flush_segment(Join::Then);
                lexer.last_group = lexer.groups.pop().map(|start| (start, lexer.out.len()));
                index += 1;
            }
            '>' => {
                lexer.before_redirect();
                index += 1;
                if at(index) == Some('>') {
                    index += 1;
                }
                if at(index) == Some('|') {
                    index += 1;
                }
                if at(index) == Some('&') {
                    // `>&2` duplicates a descriptor; `>&file` writes a file.
                    index += 1;
                    let start = index;
                    while at(index).is_some_and(|inner| inner.is_ascii_digit() || inner == '-') {
                        index += 1;
                    }
                    if index == start {
                        lexer.redirect_next = true;
                    }
                } else {
                    lexer.redirect_next = true;
                }
            }
            '<' => {
                lexer.before_redirect();
                if at(index + 1) == Some('<') {
                    if at(index + 2) == Some('<') {
                        // A here-string: the next word is ordinary data.
                        index += 3;
                        lexer.skip_next = true;
                    } else {
                        index += 2;
                        let strip_tabs = at(index) == Some('-');
                        if strip_tabs {
                            index += 1;
                        }
                        lexer.heredoc_next = Some(strip_tabs);
                    }
                } else {
                    index += 1;
                    if at(index) != Some('(') {
                        lexer.skip_next = true;
                    }
                }
            }
            other => {
                lexer.begin_word(false);
                lexer.word.push(other);
                index += 1;
            }
        }
    }
    lexer.flush_segment(Join::End);
    lexer.out
}

/// A simple command with its wrappers (`sudo`, `env`, `VAR=value`) removed.
struct Simple<'a> {
    program: String,
    args: &'a [String],
    args_quoted: &'a [bool],
    elevated: bool,
    /// Preceded by `!`, `if`, `elif`, `while` or `until`: a zero status on
    /// the line does not mean this command succeeded.
    unreliable_exit: bool,
}

/// The name of a program, without the directory it is in and without the
/// `.exe` Windows adds to it (`C:/Windows/System32/wsl.exe` is `wsl`).
fn basename(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let stem = |suffix: &str| {
        (name.len() > suffix.len()
            && name.is_char_boundary(name.len() - suffix.len())
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix))
        .then(|| &name[..name.len() - suffix.len()])
    };
    if let Some(program) = stem(".exe") {
        return program;
    }
    // `npm.cmd` is npm; `run-tests.cmd` is a script of the project's.
    [".cmd", ".bat"]
        .into_iter()
        .filter_map(stem)
        .find(|program| {
            let program = program.to_ascii_lowercase();
            WITH_SUBCOMMANDS.contains(&program.as_str()) || INTERPRETERS.contains(&program.as_str())
        })
        .unwrap_or(name)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.as_bytes()[0].is_ascii_digit()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

/// PowerShell's operators between two values: a statement with one after
/// its first word is an expression, not a command.
const POWERSHELL_OPERATORS: &[&str] = &[
    "-eq",
    "-ne",
    "-gt",
    "-ge",
    "-lt",
    "-le",
    "-like",
    "-notlike",
    "-match",
    "-notmatch",
    "-contains",
    "-notcontains",
    "-in",
    "-notin",
    "-is",
    "-isnot",
    "-and",
    "-or",
    "-f",
    "-join",
    "-split",
    "-replace",
    "+",
    "-",
    "*",
    "/",
    "%",
    // `foreach ($name in $list)`: the head of a loop.
    "in",
];

/// Whether a word is a variable or the name of a type, as PowerShell
/// writes them: `$name`, `$env:NAME`, `[int]`. A static member call
/// (`[System.IO.File]::Delete`) is not a bare value.
fn is_powershell_value(word: &str) -> bool {
    if word.contains("::") {
        return false;
    }
    word.starts_with('$')
        || word.starts_with('@')
        || (word.starts_with('[') && word.len() > 1)
        || word.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

/// The simple command a segment runs, when it runs one. Not every
/// statement does: the head of a loop, a closing brace, an assignment of a
/// value and a value on its own (which PowerShell prints) run nothing.
fn simple(segment: &Segment) -> Option<Simple<'_>> {
    let mut words = segment.words.as_slice();
    let mut quoted = segment.quoted.as_slice();
    let mut elevated = false;
    let mut unreliable_exit = false;
    macro_rules! skip {
        ($count:expr) => {{
            let count = $count.min(words.len());
            words = &words[count..];
            quoted = &quoted[count.min(quoted.len())..];
        }};
    }
    loop {
        let first = words.first()?;
        let literal = quoted.first().copied().unwrap_or(false);
        if !literal && is_assignment(first) {
            skip!(1);
            continue;
        }
        // PowerShell: `$name = …` runs what is on its right.
        if !literal
            && (first.starts_with('$') || (first.starts_with('[') && first.contains("]$")))
            && words
                .get(1)
                .is_some_and(|word| matches!(word.as_str(), "=" | "+=" | "-=" | "*=" | "/="))
        {
            skip!(2);
            continue;
        }
        // A value, alone or with an operator after it, is an expression.
        let operator_next = words
            .get(1)
            .is_some_and(|word| POWERSHELL_OPERATORS.contains(&word.to_ascii_lowercase().as_str()));
        // A quoted word alone is a program only where it names a file
        // (`"$PWD/run-tests.sh"`); a sentence in quotes is said, not run.
        let said = literal && (first.contains(char::is_whitespace) || !first.contains(['/', '\\']));
        let value = literal || is_powershell_value(first);
        if !segment.invokes
            && ((value && operator_next)
                || (words.len() == 1 && (said || (!literal && is_powershell_value(first)))))
        {
            return None;
        }
        // Nothing but punctuation: a brace that opens or closes a block.
        if !literal
            && !first.is_empty()
            && first.chars().all(|character| "{}();,".contains(character))
        {
            skip!(1);
            continue;
        }
        // Stray comparison/test operators or closing test brackets (for example
        // `= 0 ]` or `-eq 0 ]`) can never be a standalone command to track.
        if !literal
            && matches!(
                first.as_str(),
                "=" | "==" | "!=" | "]" | "]]" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge"
            )
        {
            return None;
        }
        let options = |rest: &[String]| {
            rest.iter()
                .take_while(|word| {
                    word.starts_with('-') || word.bytes().all(|byte| byte.is_ascii_digit())
                })
                .count()
        };
        match basename(first).to_ascii_lowercase().as_str() {
            "sudo" | "doas" => {
                elevated = true;
                skip!(1);
                skip!(options(words));
            }
            "!" | "if" | "elif" | "while" | "until" => {
                unreliable_exit = true;
                skip!(1);
                skip!(options(words));
            }
            "command" => {
                // `command -v foo` / `command -V foo` is a PATH/builtin lookup
                // (like `which`/`type`), NOT an execution of `foo`.
                let is_lookup = words[1..]
                    .iter()
                    .take_while(|word| word.starts_with('-') && word.as_str() != "--")
                    .any(|word| {
                        word == "-v"
                            || word == "-V"
                            || (!word.starts_with("--") && word[1..].contains(['v', 'V']))
                    });
                if is_lookup {
                    break;
                }
                skip!(1);
                skip!(options(words));
            }
            "env" | "time" | "nohup" | "builtin" | "exec" | "nice" | "ionice" | "stdbuf"
            | "xargs" | "watch" | "then" | "do" | "else" | "setsid" | "try" | "catch"
            | "finally" | "done" | "fi" | "esac" => {
                skip!(1);
                skip!(options(words));
            }
            // The head of a loop or of a definition names no command.
            "for" | "foreach" | "select" | "case" | "switch" | "function" | "param" | "in" => {
                return None;
            }
            "timeout" => {
                skip!(1);
                skip!(options(words));
                // The duration, when it has a unit (`30s`).
                if words
                    .first()
                    .is_some_and(|word| word.as_bytes().first().is_some_and(u8::is_ascii_digit))
                {
                    skip!(1);
                }
            }
            // `wsl [-d name] [-u user] [-e] [--] command …` runs the
            // command in the Linux it names.
            "wsl" => {
                skip!(1);
                loop {
                    match words.first().map(|word| word.to_ascii_lowercase()) {
                        Some(option)
                            if matches!(
                                option.as_str(),
                                "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type"
                            ) =>
                        {
                            skip!(2);
                        }
                        Some(option) if option.starts_with('-') => skip!(1),
                        _ => break,
                    }
                }
            }
            _ => break,
        }
    }
    // `$out=cargo test`: PowerShell's assignment with no spaces runs what is
    // on its right.
    let program = Some(words[0].as_str())
        .filter(|word| word.starts_with('$') && !quoted.first().copied().unwrap_or(false))
        .and_then(|word| word.split_once('='))
        .map_or(words[0].as_str(), |(_, right)| right);
    Some(Simple {
        program: basename(program).to_ascii_lowercase(),
        args: &words[1..],
        args_quoted: quoted.get(1..).unwrap_or(&[]),
        elevated,
        unreliable_exit,
    })
}

impl Simple<'_> {
    /// The words that are not options.
    fn plain(&self) -> impl Iterator<Item = &str> {
        self.args
            .iter()
            .map(String::as_str)
            .filter(|word| !word.starts_with('-'))
    }

    /// The subcommand: the first word that is not an option. For `git`,
    /// options that take a value (`-C dir`, `-c key=value`) are skipped with
    /// it.
    fn sub(&self) -> Option<&str> {
        let mut args = self.args.iter().map(String::as_str);
        while let Some(word) = args.next() {
            if self.program == "git" && matches!(word, "-C" | "-c" | "--git-dir" | "--work-tree") {
                args.next();
                continue;
            }
            if !word.starts_with('-') {
                return Some(word);
            }
        }
        None
    }

    /// The plain words after the subcommand.
    fn operands(&self) -> Vec<&str> {
        let sub = self.sub();
        let mut seen = false;
        self.plain()
            .filter(|word| {
                if !seen && Some(*word) == sub {
                    seen = true;
                    return false;
                }
                seen
            })
            .collect()
    }

    fn has(&self, long: &[&str]) -> bool {
        self.args.iter().any(|word| {
            long.iter().any(|flag| {
                word == flag
                    || word
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
        })
    }

    /// Whether a short option is present, alone or in a cluster (`-rf`).
    fn short(&self, letters: &[char]) -> bool {
        self.args.iter().any(|word| {
            word.starts_with('-')
                && !word.starts_with("--")
                && word.chars().skip(1).any(|letter| letters.contains(&letter))
        })
    }
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Programs whose non-zero exit is an answer, not a failure.
const ROUTINE: &[&str] = &[
    "grep", "egrep", "fgrep", "rg", "ag", "ack", "diff", "cmp", "comm", "test", "[", "[[", "find",
    "fd", "ls", "cat", "head", "tail", "wc", "stat", "file", "which", "whereis", "type", "hash",
    "command", "pgrep", "pidof", "ps", "kill", "pkill", "killall", "true", "false", ":", "sleep",
    "echo", "printf", "cd", "pushd", "popd", "pwd", "export", "set", "unset", "source", ".",
    "read", "wait", "lsof", "ss", "netstat", "nc", "ping", "curl", "wget", "sort", "uniq", "cut",
    "tr", "awk", "sed", "jq", "xxd", "less", "more", "tee", "mkdir", "touch", "date", "env",
    "tree", "du", "df", "basename", "dirname", "realpath", "readlink", "column", "nl", "rev",
    "tac",
];

/// Programs whose first plain word names what they do.
const WITH_SUBCOMMANDS: &[&str] = &[
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "go",
    "make",
    "gmake",
    "just",
    "git",
    "docker",
    "podman",
    "kubectl",
    "gradle",
    "gradlew",
    "mvn",
    "mvnw",
    "dotnet",
    "deno",
    "poetry",
    "uv",
    "pip",
    "pip3",
    "bundle",
    "rake",
    "mix",
    "swift",
    "zig",
    "nx",
    "turbo",
    "task",
    "tox",
    "nox",
    "composer",
    "terraform",
    "helm",
    "rails",
    "php",
    "npx",
    "bunx",
    "pnpx",
];

const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "ruby", "perl", "bash", "sh", "zsh", "php", "lua", "tsx",
    "ts-node",
];

/// Whether a word in a command's place can name a program at all, so that
/// how it ended says something. PowerShell prints values and reads
/// properties in that place (`$_.Line.Trim()`, `.Count`, `[Math]::Max(…)`,
/// `"$($_.Name) …"`, `"==="`); none of those is a check, passed or failed.
fn names_a_program(program: &str) -> bool {
    let identifier = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    // A variable on its own may hold a program (`$CC`, `$env:PYTHON`); what
    // is read from one, and the pipeline's own `$_`, does not.
    if let Some(variable) = program.strip_prefix('$') {
        let variable = variable.strip_prefix("env:").unwrap_or(variable);
        let variable = variable
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
            .unwrap_or(variable);
        return variable != "_" && identifier(variable);
    }
    program
        .chars()
        .next()
        .is_some_and(|first| first.is_alphanumeric() || first == '_')
        && !program.contains("$(")
        && !program.contains("$_")
        && !program
            .chars()
            .any(|character| character.is_control() || "()[]{}<>:;,=?|*\"'`".contains(character))
        && (!program.contains(' ') || has_program_extension(program))
}

fn has_program_extension(program: &str) -> bool {
    program.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("exe")
            || SCRIPT_CHECK_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

/// The label a command is followed by across runs.
fn label(command: &Simple<'_>) -> String {
    let program = command.program.as_str();
    let plain = |word: &str| {
        word.len() <= 48
            && !word.contains('=')
            && word.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.' | b'/')
            })
    };
    if program.starts_with("python")
        && let Some(position) = command.args.iter().position(|word| word == "-m")
        && let Some(module) = command.args.get(position + 1)
    {
        return format!("{program} -m {module}");
    }
    if WITH_SUBCOMMANDS.contains(&program) {
        let mut words = vec![program];
        let sub = command.sub().filter(|word| plain(word));
        words.extend(sub);
        // `npm run test` and `cargo xtask ci` are named by the second word.
        if matches!(sub, Some("run" | "run-script" | "exec" | "xtask" | "x"))
            && let Some(script) = command
                .operands()
                .first()
                .copied()
                .filter(|word| plain(word))
        {
            words.push(script);
        }
        return words.join(" ");
    }
    if INTERPRETERS.contains(&program)
        && let Some(script) = command.plain().next().filter(|word| plain(word))
    {
        return format!("{program} {script}");
    }
    program.to_owned()
}

/// Programs that manage files, hash them or look things up on Windows:
/// like [`ROUTINE`], none of them is a check of the project's code, however
/// it ends. Hashing a file says the file is what it is, and nothing about
/// whether the code works.
const NOT_CHECKS: &[&str] = &[
    // Copying, moving and removing.
    "cp",
    "mv",
    "rm",
    "rmdir",
    "ln",
    "chmod",
    "chown",
    "chgrp",
    "truncate",
    "install",
    "copy",
    "xcopy",
    "robocopy",
    "move",
    "del",
    "erase",
    "rd",
    "md",
    "ren",
    "rename",
    "cpi",
    "mi",
    "ri",
    "ni",
    "rni",
    // Hashes and checksums.
    "sha256sum",
    "sha1sum",
    "sha224sum",
    "sha384sum",
    "sha512sum",
    "md5sum",
    "md5",
    "shasum",
    "b2sum",
    "b3sum",
    "cksum",
    "sum",
    "crc32",
    "xxhsum",
    "certutil",
    // Looking and saying, in `cmd` and by PowerShell's short names.
    "dir",
    "where",
    "findstr",
    "cls",
    "clear",
    "ver",
    "title",
    "rem",
    "pause",
    "chcp",
    "whoami",
    "hostname",
    "tasklist",
    "taskkill",
    "gc",
    "gci",
    "gi",
    "gl",
    "sls",
    "ft",
    "fl",
    "measure",
    "write",
    "exit",
    "return",
    "throw",
    "break",
    "continue",
];

/// PowerShell commands that are a check where their verb says they need
/// not be, and the other way round.
fn powershell_routine(program: &str) -> Option<bool> {
    let verb = powershell_verb(program)?;
    Some(match verb {
        // `Test-Path` asks a question; `Test-GuestSuite` is the project's.
        "test" => matches!(
            program,
            "test-path" | "test-connection" | "test-netconnection" | "test-json"
        ),
        // `Invoke-Pester` runs the tests; these two fetch something.
        "invoke" => matches!(program, "invoke-webrequest" | "invoke-restmethod"),
        // Started and, unless waited for, not seen to end: followed as
        // what is started ([`started`]).
        "start" => matches!(program, "start-sleep" | "start-transcript"),
        _ => true,
    })
}

/// Whether a command is a pure version or help discovery probe (such as
/// `cargo --version`, `rustc -V`, or `goshcoder auto --help`), which checks
/// toolchain availability or CLI usage rather than verifying project code.
fn is_version_or_help_probe(command: &Simple<'_>) -> bool {
    let before_dashdash = command
        .args
        .iter()
        .enumerate()
        .take_while(|(_, word)| word.as_str() != "--");
    if before_dashdash.into_iter().any(|(idx, word)| {
        !command.args_quoted.get(idx).copied().unwrap_or(false)
            && matches!(word.as_str(), "--version" | "--help")
    }) {
        return true;
    }
    command.args.len() == 1
        && !command.args_quoted.first().copied().unwrap_or(false)
        && matches!(command.args[0].as_str(), "-V" | "-h" | "/?")
}

fn is_routine(command: &Simple<'_>) -> bool {
    let program = command.program.as_str();
    // Version control records and moves the work; none of it is a check of
    // whether the code works. (What it changes and what it risks are read
    // elsewhere: [`changes`], [`risk_of`].)
    if program == "git" {
        return true;
    }
    ROUTINE.contains(&program)
        || NOT_CHECKS.contains(&program)
        || powershell_routine(program).unwrap_or(false)
        || is_version_or_help_probe(command)
}

/// What a PowerShell command was given: the values of its named
/// parameters, by lower-case name, and its other words in order. A
/// parameter takes the next word as its value unless it is one of the
/// switches known here or another parameter follows it.
struct Cmdlet<'a> {
    named: Vec<(String, &'a str)>,
    positional: Vec<&'a str>,
}

impl<'a> Cmdlet<'a> {
    fn of(command: &'a Simple<'_>) -> Self {
        const SWITCHES: &[&str] = &[
            "force",
            "recurse",
            "append",
            "nonewline",
            "passthru",
            "confirm",
            "whatif",
            "verbose",
            "noclobber",
            "asbytestream",
            "raw",
            "wait",
            "nonewwindow",
            "usebasicparsing",
            "notypeinformation",
            "hidden",
            "file",
            "directory",
            "leaf",
            "container",
        ];
        let mut named = Vec::new();
        let mut positional = Vec::new();
        let mut args = command.args.iter().map(String::as_str).peekable();
        while let Some(word) = args.next() {
            let Some(name) = word
                .strip_prefix('-')
                .filter(|name| name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
            else {
                if !matches!(word, "{" | "}" | "|") {
                    positional.push(word);
                }
                continue;
            };
            let (name, attached) = match name.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (name, None),
            };
            let name = name.to_ascii_lowercase();
            let value = attached.or_else(|| {
                (!SWITCHES.contains(&name.as_str()))
                    .then(|| args.next_if(|next| !next.starts_with('-')))
                    .flatten()
            });
            if let Some(value) = value {
                named.push((name, value));
            }
        }
        Self { named, positional }
    }

    /// The value of the first of `names` that was given. PowerShell takes
    /// any prefix of a parameter's name that is long enough to be told
    /// from the others; three letters are asked for here.
    fn value(&self, names: &[&str]) -> Option<&'a str> {
        names.iter().find_map(|full| {
            self.named
                .iter()
                .find(|(given, _)| given.len() >= 3 && full.starts_with(given.as_str()))
                .map(|(_, value)| *value)
        })
    }

    /// The paths a value names: PowerShell takes a list with commas.
    fn paths(value: &str) -> impl Iterator<Item = String> + '_ {
        value
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
    }
}

/// What a command started and did not wait for, as a command line of its
/// own: `Start-Process`, `Start-Job` and `start` come back at once, and
/// what they started goes on behind the line. `None` when the command is
/// none of them, or waits (`-Wait`, `/wait`).
fn started(command: &Simple<'_>) -> Option<String> {
    match command.program.as_str() {
        "start-process" | "saps" => {
            if command
                .args
                .iter()
                .any(|word| word.eq_ignore_ascii_case("-wait"))
            {
                return None;
            }
            let cmdlet = Cmdlet::of(command);
            let file = cmdlet
                .value(&["filepath"])
                .or_else(|| cmdlet.positional.first().copied())?;
            let arguments = cmdlet
                .value(&["argumentlist"])
                .map(|list| Cmdlet::paths(list).collect::<Vec<_>>().join(" "))
                .or_else(|| {
                    (cmdlet.value(&["filepath"]).is_none() && cmdlet.positional.len() > 1)
                        .then(|| cmdlet.positional[1..].join(" "))
                })
                .unwrap_or_default();
            Some(format!("{file} {arguments}").trim().to_owned())
        }
        "start-job" | "start-threadjob" => {
            let block = command
                .args
                .iter()
                .map(String::as_str)
                .filter(|word| {
                    !matches!(*word, "{" | "}") && !word.eq_ignore_ascii_case("-scriptblock")
                })
                .collect::<Vec<_>>()
                .join(" ");
            Some(block)
        }
        // `start` in `cmd`, and PowerShell's short name for
        // `Start-Process`.
        "start" => {
            if command.args.iter().any(|word| {
                word.eq_ignore_ascii_case("/wait") || word.eq_ignore_ascii_case("-wait")
            }) {
                return None;
            }
            let rest = command
                .args
                .iter()
                .map(String::as_str)
                // Its options, and the window title `cmd` takes first.
                .filter(|word| !word.starts_with('/') && !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            Some(rest)
        }
        _ => None,
    }
}

/// Whether what a command writes to is not the project's: a device, a
/// temporary file, or the bookkeeping of a tool at work (a Ralph loop's
/// task file, the agent's own notes).
fn scratch_target(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    // Nowhere: `/dev/null`, PowerShell's `$null`, `cmd`'s `NUL`.
    matches!(lower.as_str(), "-" | "$null" | "nul" | "nul:" | "con" | "con:")
        || target.starts_with("/dev/")
        || target.starts_with("/tmp/")
        || target.starts_with("/var/tmp/")
        || target.starts_with("/private/tmp/")
        || target.starts_with("/proc/")
        // The temporary directory, by the names the shells give it.
        || [
            "$tmpdir",
            "${tmpdir",
            "$temp/",
            "$tmp/",
            "${temp}",
            "${tmp}",
            "$env:temp",
            "$env:tmp",
            "%temp%",
            "%tmp%",
            "$runner_temp",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || (!target.starts_with('/') && !target.contains("..") && is_bookkeeping(target))
}

/// What a command changes, as far as its words say.
#[derive(Debug, Eq, PartialEq)]
enum Change {
    Nothing,
    /// Files it does not name: a formatter's, a checkout's, an archive's.
    Unnamed,
    /// These files, and no others.
    Files(Vec<String>),
}

impl Change {
    /// The files named, or [`Change::Unnamed`] when a command that must
    /// change something names nothing.
    fn files<I, T>(targets: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        let targets = targets.into_iter().map(Into::into).collect::<Vec<_>>();
        if targets.is_empty() {
            Self::Unnamed
        } else {
            Self::Files(targets)
        }
    }
}

/// What a command changes besides where its output is redirected, in a way
/// this module recognizes.
fn changes(command: &Simple<'_>) -> Change {
    let unnamed = |yes: bool| {
        if yes {
            Change::Unnamed
        } else {
            Change::Nothing
        }
    };
    let sub = command.sub().unwrap_or_default();
    let checking = command.has(&["--check", "--diff", "--dry-run", "-n", "--list-different"]);
    // Operands that name files: every word that is not an option.
    let targets = || command.plain().collect::<Vec<_>>();
    let program = command.program.as_str();
    match program {
        // Removing or moving something changes it, and where it goes.
        "rm" | "rmdir" | "truncate" | "shred" | "mv" => Change::files(targets()),
        // The first operand is the mode or the owner, not a file.
        "chmod" | "chown" | "chgrp" => Change::files(targets().into_iter().skip(1)),
        // A copy changes its destination, the last operand, and nothing
        // else. `-t` names the destination elsewhere: not read here.
        "cp" | "ln" | "install" => {
            if command.has(&["--target-directory"]) || command.short(&['t']) {
                Change::Unnamed
            } else {
                Change::files(targets().last().copied())
            }
        }
        "dd" | "patch" | "rsync" | "unzip" => Change::Unnamed,
        "mkdir" | "touch" | "tee" => {
            let targets = targets();
            if targets.is_empty() {
                Change::Nothing
            } else {
                Change::files(targets)
            }
        }
        "tar" => unnamed(
            command.has(&["--extract", "--get"])
                || command
                    .args
                    .first()
                    .is_some_and(|word| !word.starts_with("--") && word.contains('x')),
        ),
        "sed" => unnamed(command.has(&["--in-place"]) || command.short(&['i'])),
        "perl" | "ruby" => unnamed(command.short(&['i'])),
        "awk" | "gawk" => unnamed(
            command
                .args
                .windows(2)
                .any(|pair| pair[0] == "-i" && pair[1] == "inplace"),
        ),
        "git" => unnamed(
            matches!(
                sub,
                "commit"
                    | "apply"
                    | "am"
                    | "checkout"
                    | "switch"
                    | "restore"
                    | "reset"
                    | "merge"
                    | "rebase"
                    | "cherry-pick"
                    | "revert"
                    | "pull"
                    | "mv"
                    | "rm"
                    | "clean"
            ) || (sub == "stash"
                && !matches!(command.operands().first().copied(), Some("list" | "show"))),
        ),
        "cargo" => unnamed(match sub {
            "fmt" => !checking && !command.args.iter().any(|word| word == "--check"),
            "clippy" => command.has(&["--fix"]),
            "fix" | "add" | "remove" | "rm" | "update" | "init" | "new" | "generate" => true,
            _ => false,
        }),
        "npm" | "pnpm" | "yarn" | "bun" => unnamed(matches!(
            sub,
            "install"
                | "i"
                | "add"
                | "remove"
                | "rm"
                | "uninstall"
                | "un"
                | "update"
                | "upgrade"
                | "up"
                | "init"
                | "ci"
                | "dedupe"
                | "link"
        )),
        "go" => unnamed(
            matches!(sub, "get" | "fmt" | "generate")
                || (sub == "mod"
                    && matches!(
                        command.operands().first().copied(),
                        Some("tidy" | "init" | "edit" | "vendor")
                    )),
        ),
        "poetry" | "uv" | "pipenv" => unnamed(matches!(
            sub,
            "add" | "remove" | "lock" | "update" | "init" | "sync"
        )),
        "composer" => unnamed(matches!(sub, "require" | "remove" | "update" | "install")),
        "bundle" => unnamed(matches!(sub, "add" | "remove" | "update" | "install")),
        "rustfmt" | "black" | "isort" | "autopep8" | "yapf" | "swiftformat" | "stylua" => {
            unnamed(!checking)
        }
        "gofmt" | "goimports" | "shfmt" => unnamed(command.short(&['w'])),
        "clang-format" => unnamed(command.short(&['i'])),
        "prettier" => unnamed(command.has(&["--write"]) || command.short(&['w'])),
        "ruff" => {
            unnamed((sub == "format" && !checking) || command.has(&["--fix", "--unsafe-fixes"]))
        }
        "eslint" | "stylelint" | "biome" | "rubocop" | "oxlint" | "tslint" | "standard" => unnamed(
            command.has(&[
                "--fix",
                "--write",
                "--apply",
                "--autocorrect",
                "--autocorrect-all",
            ]) || (command.program == "rubocop" && command.short(&['a', 'A'])),
        ),
        "deno" | "zig" | "terraform" | "dprint" | "mix" | "dart" => {
            unnamed(matches!(sub, "fmt" | "format") && !checking)
        }
        _ => windows_changes(command),
    }
}

/// [`changes`] for the commands of PowerShell and `cmd`.
fn windows_changes(command: &Simple<'_>) -> Change {
    let cmdlet = Cmdlet::of(command);
    let path = || cmdlet.value(&["path", "literalpath", "filepath"]);
    // `cmd` writes its options with a slash (`del /q x`); they name no file.
    let plain = || {
        cmdlet
            .positional
            .iter()
            .copied()
            .filter(|word| !(word.starts_with('/') && word.len() <= 3))
            .collect::<Vec<_>>()
    };
    let listed = |values: Vec<&str>| Change::files(values.into_iter().flat_map(Cmdlet::paths));
    match command.program.as_str() {
        // What is written to, created or emptied: the path it is given.
        "set-content" | "add-content" | "clear-content" | "out-file" | "export-csv"
        | "export-clixml" | "new-item" | "ni" | "md" | "start-transcript" => listed(
            path()
                .or_else(|| plain().first().copied())
                .into_iter()
                .collect(),
        ),
        // `Tee-Object -Variable name` keeps a copy in memory.
        "tee-object" => match path().or_else(|| plain().first().copied()) {
            Some(file) => listed(vec![file]),
            None => Change::Nothing,
        },
        // What is removed, and what is moved together with where it goes.
        "remove-item" | "ri" | "del" | "erase" | "rd" | "move-item" | "mi" | "move"
        | "rename-item" | "rni" | "ren" | "rename" => {
            let mut all = plain();
            all.extend(path());
            all.extend(cmdlet.value(&["destination"]));
            listed(all)
        }
        // A copy changes where it goes.
        "copy-item" | "cpi" | "copy" | "xcopy" | "robocopy" => listed(
            cmdlet
                .value(&["destination"])
                .or_else(|| plain().get(1).copied())
                .into_iter()
                .collect(),
        ),
        "expand-archive" | "compress-archive" => listed(
            cmdlet
                .value(&["destinationpath"])
                .or_else(|| plain().get(1).copied())
                .into_iter()
                .collect(),
        ),
        "invoke-webrequest" | "iwr" | "invoke-restmethod" => match cmdlet.value(&["outfile"]) {
            Some(file) => listed(vec![file]),
            None => Change::Nothing,
        },
        // Where what it starts writes its output.
        "start-process" | "saps" => {
            let targets = ["redirectstandardoutput", "redirectstandarderror"]
                .into_iter()
                .filter_map(|name| cmdlet.value(&[name]))
                .collect::<Vec<_>>();
            if targets.is_empty() {
                Change::Nothing
            } else {
                listed(targets)
            }
        }
        _ => Change::Nothing,
    }
}

const PUBLISHERS: &[(&str, &[&str])] = &[
    ("npm", &["publish", "unpublish", "deprecate"]),
    ("pnpm", &["publish"]),
    ("yarn", &["publish"]),
    ("bun", &["publish"]),
    ("cargo", &["publish", "yank"]),
    ("twine", &["upload"]),
    ("poetry", &["publish"]),
    ("uv", &["publish"]),
    ("gem", &["push", "yank"]),
    ("docker", &["push"]),
    ("podman", &["push"]),
    ("vsce", &["publish"]),
    ("terraform", &["apply", "destroy", "import", "taint"]),
    ("tofu", &["apply", "destroy"]),
    ("pulumi", &["up", "destroy", "refresh"]),
    (
        "kubectl",
        &[
            "apply", "delete", "replace", "patch", "scale", "rollout", "drain", "cordon", "create",
            "edit", "set",
        ],
    ),
    (
        "helm",
        &["install", "upgrade", "uninstall", "delete", "rollback"],
    ),
    ("ansible-playbook", &[]),
    ("dropdb", &[]),
    ("shutdown", &[]),
    ("reboot", &[]),
    ("halt", &[]),
    ("poweroff", &[]),
];

const DATABASE_CLIENTS: &[&str] = &[
    "psql",
    "mysql",
    "mariadb",
    "sqlite3",
    "sqlcmd",
    "mongosh",
    "mongo",
    "clickhouse-client",
    "duckdb",
    "cqlsh",
    "bq",
];

const DESTRUCTIVE_SQL: &[&str] = &[
    "drop table",
    "drop database",
    "drop schema",
    "drop index",
    "drop column",
    "truncate table",
    "truncate ",
    "dropdatabase(",
    ".drop(",
    "delete from",
];

/// The recognized high-risk shapes of one simple command.
fn risk_of(
    command: &Simple<'_>,
    previous: Option<&str>,
    segment: &Segment,
    lowered: &str,
) -> Option<Risk> {
    let risk = |kind, what| Some(Risk { kind, what });
    if command.elevated {
        return risk("elevated", "runs with elevated privileges (sudo)");
    }
    let program = command.program.as_str();
    let sub = command.sub().unwrap_or_default();
    let operands = command.operands();
    match program {
        "rm" if command.short(&['r', 'R']) || command.has(&["--recursive"]) => {
            return risk("recursive-delete", "deletes a directory tree");
        }
        "git" => match sub {
            "push"
                if command.has(&[
                    "--force",
                    "--force-with-lease",
                    "--mirror",
                    "--delete",
                    "--prune",
                ]) || command.short(&['f', 'd'])
                    || operands
                        .iter()
                        .any(|word| word.starts_with('+') || word.starts_with(':')) =>
            {
                return risk("git-force-push", "rewrites or deletes history on a remote");
            }
            "reset" if command.has(&["--hard"]) => {
                return risk("git-reset-hard", "discards commits and uncommitted work");
            }
            "clean" if command.short(&['f']) || command.has(&["--force"]) => {
                return risk("git-clean", "deletes untracked files");
            }
            "checkout" | "restore" | "switch"
                if command.short(&['f'])
                    || command.has(&["--force", "--discard-changes"])
                    || operands.iter().any(|word| matches!(*word, "." | ":/")) =>
            {
                return risk("git-discard", "discards uncommitted work across the tree");
            }
            "branch" if command.short(&['D']) => {
                return risk("git-branch-delete", "force-deletes a branch");
            }
            "stash" if matches!(operands.first().copied(), Some("drop" | "clear")) => {
                return risk("git-stash-drop", "deletes stashed work");
            }
            "rebase" | "filter-branch" | "filter-repo" => {
                return risk("git-history-rewrite", "rewrites commit history");
            }
            _ => {}
        },
        "dd" if command.args.iter().any(|word| word.starts_with("of=")) => {
            return risk("raw-write", "writes raw data over a file or device");
        }
        "shred" | "wipefs" | "fdisk" | "parted" | "sfdisk" => {
            return risk("disk", "destroys data on a file or disk");
        }
        "chmod" | "chown" | "chgrp" if command.short(&['R']) || command.has(&["--recursive"]) => {
            return risk(
                "recursive-permissions",
                "changes permissions across a directory tree",
            );
        }
        "find"
            if command.args.iter().any(|word| word == "-delete")
                || command.args.windows(2).any(|pair| {
                    matches!(pair[0].as_str(), "-exec" | "-execdir" | "-ok")
                        && basename(&pair[1]) == "rm"
                }) =>
        {
            return risk("find-delete", "deletes every file a search matches");
        }
        "docker" | "podman"
            if operands.first().copied() == Some("prune")
                || sub == "prune"
                || (sub == "volume" && operands.first().copied() == Some("rm")) =>
        {
            return risk("container-prune", "deletes container data");
        }
        "gh" if matches!(
            (sub, operands.first().copied()),
            ("release", Some("create" | "delete"))
                | ("pr", Some("merge"))
                | ("repo", Some("delete" | "archive" | "rename"))
        ) =>
        {
            return risk(
                "publish",
                "publishes or changes something outside this machine",
            );
        }
        "cargo" if matches!(sub, "add" | "remove" | "rm") => {
            return risk("dependency", "changes the project's dependencies");
        }
        "npm" | "pnpm" | "yarn" | "bun"
            if matches!(sub, "add" | "remove" | "uninstall" | "un" | "rm")
                || (matches!(sub, "install" | "i") && !operands.is_empty()) =>
        {
            return risk("dependency", "changes the project's dependencies");
        }
        "go" if sub == "get" && !operands.is_empty() => {
            return risk("dependency", "changes the project's dependencies");
        }
        "poetry" | "uv" | "pipenv" | "bundle" if matches!(sub, "add" | "remove") => {
            return risk("dependency", "changes the project's dependencies");
        }
        "composer" if matches!(sub, "require" | "remove") => {
            return risk("dependency", "changes the project's dependencies");
        }
        "dotnet" if sub == "add" && operands.contains(&"package") => {
            return risk("dependency", "changes the project's dependencies");
        }
        "redis-cli"
            if command.args.iter().any(|word| {
                matches!(word.to_ascii_lowercase().as_str(), "flushall" | "flushdb")
            }) =>
        {
            return risk("database", "deletes database contents");
        }
        "prisma" | "rails" | "rake" | "diesel" | "sqlx"
            if command.args.iter().any(|word| {
                matches!(
                    word.as_str(),
                    "reset" | "drop" | "db:drop" | "db:reset" | "--force-reset" | "db:schema:load"
                )
            }) =>
        {
            return risk("database", "drops or resets a database");
        }
        _ => {}
    }
    if DATABASE_CLIENTS.contains(&program)
        && DESTRUCTIVE_SQL
            .iter()
            .any(|needle| lowered.contains(needle))
    {
        return risk("database", "runs destructive SQL");
    }
    if SHELLS.contains(&program)
        && segment.fed
        && previous.is_some_and(|program| matches!(program, "curl" | "wget" | "fetch"))
    {
        return risk("remote-script", "runs a script downloaded from the network");
    }
    if let Some((_, subs)) = PUBLISHERS.iter().find(|(name, _)| *name == program)
        && (subs.is_empty() || subs.contains(&sub))
    {
        return risk(
            "publish",
            "publishes, deploys or changes something outside this workspace",
        );
    }
    if sub == "deploy" || (program == "gcloud" && operands.contains(&"deploy")) {
        return risk("publish", "deploys outside this workspace");
    }
    None
}

/// Classifies a shell command line by pattern. See the module documentation
/// for what this can and cannot see.
pub fn analyze_shell(command: &str) -> Shell {
    analyze_shell_at(command, 0)
}

/// Whether `command` invokes at least one substantive build/test/verification
/// command rather than only routine readers, sleep/wait loops, or file helpers.
pub fn has_substantive_check_signature(command: &str) -> bool {
    analyze_shell(command).signature.is_some()
}

const SCRIPT_CHECK_EXTENSIONS: &[&str] = &[
    "sh", "bash", "zsh", "py", "ps1", "bat", "cmd", "rb", "pl", "js", "mjs", "cjs", "ts", "mts",
    "cts", "lua", "php",
];

fn parse_script_signature(sig: &str) -> Option<(Option<String>, String)> {
    let mut parts = sig.split_whitespace();
    let first = parts.next()?;
    let candidate = match (parts.next(), parts.next()) {
        (None, None) => first,
        (Some(second), None)
            if INTERPRETERS.contains(&first) || matches!(first, "pwsh" | "powershell" | "cmd") =>
        {
            second
        }
        _ => return None,
    };
    let normalized = candidate.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    let (dir, base) = match trimmed.rsplit_once('/') {
        Some((d, b)) => (Some(d.trim_end_matches('/').to_owned()), b),
        None => (None, trimmed),
    };
    let (stem, ext) = base.rsplit_once('.')?;
    if stem.is_empty()
        || !SCRIPT_CHECK_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
    {
        return None;
    }
    Some((dir.filter(|d| !d.is_empty()), base.to_ascii_lowercase()))
}

fn same_atomic_check_signature(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if let (Some(mod_a), Some(mod_b)) = (
        a.strip_prefix("python -m ")
            .or_else(|| a.strip_prefix("python3 -m ")),
        b.strip_prefix("python -m ")
            .or_else(|| b.strip_prefix("python3 -m ")),
    ) {
        return mod_a.trim() == mod_b.trim();
    }
    if let (Some((dir_a, base_a)), Some((dir_b, base_b))) =
        (parse_script_signature(a), parse_script_signature(b))
    {
        if base_a != base_b {
            return false;
        }
        return match (dir_a, dir_b) {
            (None, _) | (_, None) => true,
            (Some(da), Some(db)) => {
                da.eq_ignore_ascii_case(&db)
                    || (da.starts_with('/')
                        && da
                            .to_ascii_lowercase()
                            .ends_with(&format!("/{}", db.to_ascii_lowercase())))
                    || (db.starts_with('/')
                        && db
                            .to_ascii_lowercase()
                            .ends_with(&format!("/{}", da.to_ascii_lowercase())))
            }
        };
    }
    false
}

/// Whether a reliable passing check signature `passed_sig` covers every atomic
/// check component in `prior_sig` (accounting for direct-script vs
/// interpreter-prefixed invocations such as `f02-regress.sh` and
/// `bash scripts/f02-regress.sh`, as well as `&&`-chained reliable passes).
pub fn same_check_signature(passed_sig: &str, prior_sig: &str) -> bool {
    if passed_sig == prior_sig {
        return true;
    }
    let passed_parts: Vec<&str> = passed_sig
        .split(" && ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let prior_parts: Vec<&str> = prior_sig
        .split(" && ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if passed_parts.is_empty() || prior_parts.is_empty() {
        return false;
    }
    prior_parts.iter().all(|prior| {
        passed_parts
            .iter()
            .any(|passed| same_atomic_check_signature(passed, prior))
    })
}

fn analyze_shell_at(command: &str, depth: usize) -> Shell {
    let lowered = command.to_ascii_lowercase();
    let segments = segments(command);
    let mut shell = Shell {
        exit_reliable: true,
        ..Shell::default()
    };
    let mut labels = Vec::new();
    // The commands worth following that were put in the background.
    let mut behind = Vec::new();
    let mut previous: Option<String> = None;
    // Inside the block of a `Start-Job { … }` that the separators in it
    // split over several segments: how many braces are still open.
    let mut job_depth = 0_i32;
    let braces = |segment: &Segment| {
        segment
            .words
            .iter()
            .fold(0_i32, |depth, word| match word.as_str() {
                "{" => depth + 1,
                "}" => depth - 1,
                _ => depth,
            })
    };
    // `set -e` at the head of a script: a command that fails ends it.
    // `set -o pipefail` (or `set -euo pipefail`) propagates pipeline failures.
    let errexit = segments
        .iter()
        .take_while(|seg| seg.words.first().is_some_and(|word| word == "set"))
        .any(|seg| {
            seg.words[1..].iter().any(|word| {
                word == "errexit"
                    || (word.starts_with('-') && !word.starts_with("--") && word.contains('e'))
            })
        });
    let pipefail = segments
        .iter()
        .take_while(|seg| seg.words.first().is_some_and(|word| word == "set"))
        .any(|seg| {
            seg.words[1..].windows(2).any(|pair| {
                (pair[0] == "-o"
                    || (pair[0].starts_with('-')
                        && !pair[0].starts_with("--")
                        && pair[0].ends_with('o')))
                    && pair[1] == "pipefail"
            })
        });
    for (index, segment) in segments.iter().enumerate() {
        let in_job = job_depth > 0;
        if in_job {
            job_depth += braces(segment);
        }
        shell.writes.extend(segment.redirects.iter().cloned());
        let Some(command) = simple(segment) else {
            // Nothing but assignments, a value, the head of a loop, or a
            // bare redirection (`> file`).
            previous = None;
            continue;
        };
        // Whether a zero exit status of the line says this command
        // succeeded: it is the line's last, or everything after it runs
        // only if it did (`&&`, or any way at all under `set -e`), or
        // hands its status on. Under `set -o pipefail`, a non-zero exit
        // from an upstream pipe stage propagates through the pipeline.
        let reports = !command.unreliable_exit
            && (!segment.piped || pipefail)
            && reports_exit(&segments[index..], errexit, pipefail);
        let detached = segment.detached || in_job;
        // `bash -c '…'`, `cmd /c …`, `powershell -Command …` and `eval '…'`
        // are read as the command they run; so is what `Start-Process`
        // and its like start, which is not waited for, and any unquoted
        // script block (`ForEach-Object { … }`, `Where-Object { … }`).
        let (nested, started) = match started(&command) {
            Some(script) => {
                if matches!(command.program.as_str(), "start-job" | "start-threadjob") {
                    job_depth = braces(segment).max(0);
                }
                (Some(script), true)
            }
            None => (
                nested_script(&command).or_else(|| script_block(&command)),
                false,
            ),
        };
        match changes(&command) {
            Change::Nothing => {}
            Change::Unnamed => shell.opaque = true,
            Change::Files(files) => shell.writes.extend(files),
        }
        if let Some(script) = nested.filter(|_| depth < 3) {
            let inner = analyze_shell_at(&script, depth + 1);
            shell.opaque |= inner.opaque;
            shell.writes.extend(inner.writes);
            if shell.risk.is_none() {
                shell.risk = inner.risk;
            }
            if let Some(signature) = inner.signature {
                if detached || inner.detached || started {
                    behind.push(signature);
                } else {
                    labels.push(signature);
                    shell.exit_reliable &= inner.exit_reliable && reports;
                }
            }
            if command.elevated && shell.risk.is_none() {
                shell.risk = risk_of(&command, previous.as_deref(), segment, &lowered);
            }
        } else {
            if shell.risk.is_none() {
                shell.risk = risk_of(&command, previous.as_deref(), segment, &lowered);
            }
            if !is_routine(&command) && names_a_program(&command.program) {
                if detached {
                    behind.push(label(&command));
                } else {
                    labels.push(label(&command));
                    shell.exit_reliable &= reports;
                }
            }
        }
        previous = Some(command.program);
    }
    // Where its output goes nowhere, or to a temporary file, nothing of
    // the project's is written.
    shell.writes.retain(|target| !scratch_target(target));
    shell.writes.sort();
    shell.writes.dedup();
    shell.mutating = shell.opaque || !shell.writes.is_empty();
    // A line that only starts things in the background has no result of
    // its own. One that also runs something to its end is followed for
    // that: a server started behind a test run is not the check.
    if labels.is_empty() && !behind.is_empty() {
        labels = behind;
        shell.detached = true;
        shell.exit_reliable = false;
    }
    labels.dedup();
    if !labels.is_empty() {
        labels.truncate(3);
        shell.signature = Some(labels.join(" && "));
    }
    shell
}

/// Programs that only read: they show a file, list a directory, search or
/// count, and change nothing, start nothing and reach nothing outside this
/// machine. This is a list of what is known to be so, for the one place
/// where "it did nothing but look" has to be said with confidence
/// ([`looks_up_only`]); a program that is not here may be harmless too.
const READERS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "wc",
    "ls",
    "dir",
    "stat",
    "file",
    "du",
    "df",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "findstr",
    "sort",
    "uniq",
    "cut",
    "tr",
    "jq",
    "diff",
    "cmp",
    "comm",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "column",
    "nl",
    "rev",
    "tac",
    "pwd",
    "cd",
    "echo",
    "printf",
    "test",
    "[",
    "[[",
    "true",
    "false",
    ":",
    "type",
    "which",
    "whereis",
    "where",
    "whoami",
    "sha256sum",
    "sha1sum",
    "sha512sum",
    "md5sum",
    "shasum",
    "cksum",
    "gc",
    "gci",
    "gi",
    "gl",
    "sls",
    "ft",
    "fl",
    "measure",
    "get-content",
    "get-childitem",
    "get-item",
    "get-itemproperty",
    "get-filehash",
    "get-location",
    "get-date",
    "select-string",
    "select-object",
    "where-object",
    "sort-object",
    "measure-object",
    "group-object",
    "compare-object",
    "format-table",
    "format-list",
    "out-string",
    "out-host",
    "out-null",
    "write-output",
    "write-host",
    "test-path",
    "resolve-path",
    "split-path",
    "join-path",
    "set-location",
    "push-location",
    "pop-location",
    "convertfrom-json",
    "convertto-json",
];

/// The subcommands of `git` that only read the repository.
const GIT_READERS: &[&str] = &[
    "diff",
    "grep",
    "status",
    "log",
    "show",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "rev-list",
    "merge-base",
    "cat-file",
    "describe",
    "blame",
    "shortlog",
];

/// Whether a command line does nothing but look things up on this machine:
/// every command on it is one known to only read ([`READERS`], `find`
/// without an action, the reading subcommands of `git`), nothing is
/// written or started, and nothing is run that this module does not know.
/// What it reads is not judged here.
pub fn looks_up_only(command: &str) -> bool {
    looks_up_only_at(command, 0)
}

fn looks_up_only_at(command: &str, depth: usize) -> bool {
    let shell = analyze_shell(command);
    if command.trim().is_empty()
        || shell.mutating
        || shell.detached
        || shell.risk.is_some()
        || shell.signature.is_some()
        // A substitution in a here-document, or deeper than is followed, is
        // run without having been looked at.
        || (command.contains("<<") && (command.contains("$(") || command.contains('`')))
        || command.matches("$(").count() > 3
    {
        return false;
    }
    segments(command).iter().all(|segment| {
        if segment.detached || segment.invokes {
            return false;
        }
        // `NAME=value program`: some names make a reader run something else.
        if segment.words.len() > 1
            && !segment.quoted.first().copied().unwrap_or(false)
            && is_assignment(&segment.words[0])
        {
            return false;
        }
        let Some(command) = simple(segment) else {
            // A value, an assignment, the head of a loop: nothing is run.
            return true;
        };
        if command.elevated {
            return false;
        }
        if let Some(script) = nested_script(&command) {
            return depth < 3 && looks_up_only_at(&script, depth + 1);
        }
        let block_ok = match script_block(&command) {
            Some(script) => depth < 3 && looks_up_only_at(&script, depth + 1),
            None => true,
        };
        if !block_ok {
            return false;
        }
        match command.program.as_str() {
            "git" => git_reads_only(&command),
            // `find` reads unless it is told to act on what it finds.
            "find" => !command.args.iter().any(|word| {
                matches!(
                    word.as_str(),
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
            }),
            "fd" => !command.args.iter().any(|word| {
                matches!(word.as_str(), "-x" | "--exec" | "-X" | "--exec-batch")
                    || word.starts_with("--exec=")
                    || word.starts_with("--exec-batch=")
                    || word.starts_with("-x")
                    || word.starts_with("-X")
            }),
            // `sed -n 5,10p file` reads; told to write or execute, it does not.
            "sed" => sed_reads_only(command.args),
            // `sort -o file` writes a file in place.
            "sort" => !command.args.iter().any(|word| {
                word == "-o"
                    // Long options may be cut short: `--outp`, `--compress-prog`,
                    // which names a program to run.
                    || word.starts_with("--o")
                    || word.starts_with("--co")
                    || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains('o'))
            }),
            // `rg --pre=<cmd>` runs an arbitrary preprocessor.
            "rg" => !command
                .args
                .iter()
                .any(|word| word == "--pre" || word.starts_with("--pre=")),
            // `less -o file` writes to a log file.
            "less" => !command.args.iter().any(|word| {
                matches!(word.as_str(), "-o" | "-O" | "--log-file")
                    || word.starts_with("--log-file=")
                    || (word.starts_with('-')
                        && !word.starts_with("--")
                        && word[1..].contains(['o', 'O']))
            }),
            // A second operand is the file it writes.
            "uniq" => {
                command
                    .args
                    .iter()
                    .filter(|word| !word.starts_with('-'))
                    .count()
                    <= 1
            }
            program => READERS.contains(&program),
        }
    })
}

fn git_reads_only(command: &Simple<'_>) -> bool {
    let mut sub = None;
    let mut args = command.args.iter().map(String::as_str);
    while let Some(word) = args.next() {
        if sub.is_none() {
            // Global options before the subcommand: `-c`, `--config-env`,
            // `--exec-path`, `--git-dir`, `--work-tree`, and `-p`/`--paginate`
            // can invoke arbitrary commands or reach outside the repository.
            if word == "-C" {
                args.next();
                continue;
            }
            if word == "-c"
                || word.starts_with("-c")
                || word == "--config-env"
                || word.starts_with("--config-env=")
                || word == "--exec-path"
                || word.starts_with("--exec-path=")
                || word == "--git-dir"
                || word.starts_with("--git-dir=")
                || word == "--work-tree"
                || word.starts_with("--work-tree=")
                || matches!(word, "-p" | "--paginate")
            {
                return false;
            }
            if !word.starts_with('-') {
                sub = Some(word);
            }
        } else if matches!(
            word,
            "--output" | "--ext-diff" | "--textconv" | "--open-files-in-pager"
        ) || word.starts_with("--output=")
            || word.starts_with("--open-files-in-pager=")
            || (sub == Some("grep") && word.starts_with("-O"))
        {
            return false;
        }
    }
    sub.is_some_and(|sub| GIT_READERS.contains(&sub))
}

fn sed_reads_only(args: &[String]) -> bool {
    let mut scripts = Vec::new();
    let mut expect_script = false;
    let mut end_options = false;
    let mut first_plain = None;
    for arg in args {
        let word = arg.as_str();
        if expect_script {
            scripts.push(word);
            expect_script = false;
            continue;
        }
        if !end_options && word == "--" {
            end_options = true;
            continue;
        }
        if !end_options && word.starts_with('-') && word.len() > 1 {
            if word == "--in-place"
                || word.starts_with("--in-place=")
                || word == "--file"
                || word.starts_with("--file=")
            {
                return false;
            }
            if word == "--expression" {
                expect_script = true;
                continue;
            }
            if let Some(expr) = word.strip_prefix("--expression=") {
                scripts.push(expr);
                continue;
            }
            if !word.starts_with("--") {
                let flags = &word[1..];
                if flags.contains(['i', 'f']) {
                    return false;
                }
                if let Some(pos) = flags.find('e') {
                    let after = &flags[pos + 1..];
                    if after.is_empty() {
                        expect_script = true;
                    } else {
                        scripts.push(after);
                    }
                    continue;
                }
            }
            continue;
        }
        if first_plain.is_none() {
            first_plain = Some(word);
        }
    }
    if scripts.is_empty()
        && let Some(plain) = first_plain
    {
        scripts.push(plain);
    }
    !scripts.into_iter().any(sed_command_writes_or_execs)
}

fn sed_command_writes_or_execs(script: &str) -> bool {
    for part in script.split([';', '\n']) {
        let mut rest = part.trim_start();
        loop {
            let before = rest;
            rest = rest.trim_start_matches(|c: char| {
                c.is_ascii_whitespace()
                    || c.is_ascii_digit()
                    || matches!(c, ',' | '$' | '+' | '~' | '!' | '{' | '}')
            });
            if let Some(after_slash) = rest.strip_prefix('/') {
                let mut chars = after_slash.char_indices();
                let mut closed = None;
                while let Some((i, ch)) = chars.next() {
                    if ch == '\\' {
                        chars.next();
                    } else if ch == '/' {
                        closed = Some(i + 1);
                        break;
                    }
                }
                match closed {
                    Some(end) => rest = &after_slash[end..],
                    None => return true,
                }
            }
            if rest == before {
                break;
            }
        }
        let Some(cmd) = rest.chars().next() else {
            continue;
        };
        if matches!(cmd, 'e' | 'w' | 'W' | 'r' | 'R') {
            return true;
        }
        if cmd == 's' {
            let mut chars = rest[1..].chars();
            let Some(delim) = chars.next() else {
                continue;
            };
            let mut count = 0_u8;
            let mut flags = String::new();
            while let Some(ch) = chars.next() {
                if count < 2 {
                    if ch == '\\' {
                        chars.next();
                    } else if ch == delim {
                        count += 1;
                    }
                } else {
                    flags.push(ch);
                }
            }
            if flags.contains(['e', 'w', 'W']) {
                return true;
            }
        }
    }
    false
}

/// The body of an unquoted script block (`{ … }`) passed to a command,
/// as in PowerShell's `Where-Object { … }` or `ForEach-Object { … }`.
fn script_block(command: &Simple<'_>) -> Option<String> {
    let open = command.args.iter().enumerate().position(|(i, word)| {
        word == "{" && !command.args_quoted.get(i).copied().unwrap_or(false)
    })?;
    let mut depth = 0_usize;
    let mut body: Vec<String> = Vec::new();
    for (i, word) in command.args[open + 1..].iter().enumerate() {
        let quoted = command
            .args_quoted
            .get(open + 1 + i)
            .copied()
            .unwrap_or(false);
        if !quoted && word == "{" {
            depth += 1;
            body.push(word.clone());
        } else if !quoted && word == "}" {
            if depth == 0 {
                break;
            }
            depth -= 1;
            body.push(word.clone());
        } else if quoted && word.contains(char::is_whitespace) && !word.contains(['"', '`']) {
            // Read again below: a sentence in quotes stays one word.
            body.push(format!("\"{word}\""));
        } else {
            body.push(word.clone());
        }
    }
    let joined = body.join(" ");
    (!joined.trim().is_empty()).then_some(joined)
}

/// The command line a shell or a wrapper is given to run, when it is given
/// one in so many words.
fn nested_script(command: &Simple<'_>) -> Option<String> {
    let after = |found: &dyn Fn(&str) -> bool| {
        command
            .args
            .iter()
            .position(|word| found(word))
            .map(|position| command.args[position + 1..].join(" "))
            .filter(|script| !script.trim().is_empty())
    };
    match command.program.as_str() {
        program if SHELLS.contains(&program) => command
            .args
            .iter()
            .position(|word| {
                word == "-c"
                    || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains('c'))
            })
            .and_then(|position| command.args.get(position + 1))
            .cloned(),
        "eval" | "invoke-expression" | "iex" => Some(command.args.join(" ")),
        "cmd" => after(&|word| word.eq_ignore_ascii_case("/c") || word.eq_ignore_ascii_case("/k")),
        "powershell" | "pwsh" => after(&|word| {
            let word = word.to_ascii_lowercase();
            word.len() >= 2 && word.starts_with('-') && "-command".starts_with(&word)
        }),
        _ => None,
    }
}

/// Whether the line's exit status is the first of these commands' own:
/// nothing follows it, or what follows runs only when it succeeded (`&&`,
/// or anything under `set -e`), or hands its status on (`; exit $?`,
/// `|| exit 1`, PowerShell's `if ($LASTEXITCODE -ne 0) { exit … }`).
fn reports_exit(from: &[Segment], errexit: bool, pipefail: bool) -> bool {
    let Some((first, rest)) = from.split_first() else {
        return true;
    };
    let words = |segment: &Segment| {
        segment
            .words
            .iter()
            .map(|word| word.to_ascii_lowercase())
            .filter(|word| !matches!(word.as_str(), "{" | "}"))
            .collect::<Vec<_>>()
    };
    let status = |word: &str| matches!(word, "$?" | "$lastexitcode");
    let leaves = |segment: &Segment| {
        let words = words(segment);
        match words.as_slice() {
            [exit, code] if matches!(exit.as_str(), "exit" | "return") => {
                status(code) || code.parse::<u32>().is_ok_and(|code| code != 0)
            }
            [throw, ..] => throw == "throw",
            _ => false,
        }
    };
    match (first.join, rest) {
        (Join::End, _) | (_, []) => true,
        // `set -e` does not leave when a command before the last of an `&&`
        // list fails, so what follows the list hides the failure.
        (Join::And, _) => reports_exit(rest, false, pipefail),
        (Join::Pipe, _) if pipefail => reports_exit(rest, errexit, pipefail),
        (Join::Then, _) if errexit => reports_exit(rest, errexit, pipefail),
        // `check || exit 1`: a failure leaves with one, a success goes on.
        (Join::Or, [next]) => leaves(next),
        // `check; exit $?`.
        (Join::Then, [next]) => {
            let words = words(next);
            matches!(words.as_slice(), [exit, code] if exit == "exit" && status(code))
        }
        // `check; if ($LASTEXITCODE -ne 0) { exit 1 }`.
        (Join::Then, [head, test, body]) => {
            let test = words(test);
            words(head) == ["if"]
                && matches!(test.as_slice(), [value, op, zero]
                    if value == "$lastexitcode" && op == "-ne" && zero == "0")
                && leaves(body)
        }
        _ => false,
    }
}

/// Whether the shell did not find the program a check is named after. A
/// script that ran and missed a tool of its own is a check that failed.
fn program_not_found(output: &str, signature: &str) -> bool {
    let named = |program: &str| {
        let program = basename(program.trim_matches(['\'', '"', '`'])).to_ascii_lowercase();
        !program.is_empty() && signature.split_whitespace().any(|word| word == program)
    };
    output.lines().any(|line| {
        if let Some((before, _)) = line.split_once(": command not found") {
            return named(before.rsplit(": ").next().unwrap_or(before).trim());
        }
        // cmd: 'x' is not recognized …; PowerShell: The term 'x' is not
        // recognized …
        line.split_once("' is not recognized as")
            .and_then(|(before, _)| before.rsplit_once('\''))
            .is_some_and(|(_, program)| named(program))
    })
}

/// Whether output carries one of the unmistakable failure lines of a common
/// toolchain.
///
/// Used only where the exit status says nothing, which is when a command's
/// output was piped into `tail` or `grep`. It is a fixed list of markers, so
/// it misses what it does not list.
pub fn output_reports_failure(output: &str) -> bool {
    const MARKERS: &[&str] = &[
        "test result: FAILED",
        "error: could not compile",
        "error[E",
        "Traceback (most recent call last)",
        "FAILED (failures=",
        "FAILED (errors=",
        "npm ERR!",
        "error TS",
        "--- FAIL:",
        "make: *** [",
        "BUILD FAILED",
        "Segmentation fault",
        "panicked at",
        "FAILURE: Build failed",
        "Compilation failed",
    ];
    if MARKERS.iter().any(|marker| output.contains(marker)) {
        return true;
    }
    output.lines().any(|line| {
        let line = line.trim();
        // The status a line printed for itself, as `echo "exit=$?"` and
        // `"python exit=$LASTEXITCODE"` do: the line ends in it.
        if echoes_failed_exit(line) {
            return true;
        }
        let counted = |word: &str| {
            line.split(word).next().is_some_and(|before| {
                line.contains(word)
                    && before
                        .trim_end()
                        .rsplit(|character: char| !character.is_ascii_digit())
                        .next()
                        .is_some_and(|digits| digits.parse::<u32>().is_ok_and(|count| count > 0))
            })
        };
        // pytest's `== 1 failed, 3 passed ==`, jest's `Tests: 1 failed`,
        // vitest's `Test Files  1 failed`, mocha's `1 failing`, go's `FAIL`.
        (line.starts_with('=') && (counted(" failed") || counted(" error")))
            || ((line.starts_with("Tests:")
                || line.starts_with("Test Files")
                || line.starts_with("Test Suites:"))
                && counted(" failed"))
            || (counted(" failing") && line.split_whitespace().count() == 2)
            || line == "FAIL"
            || line.starts_with("FAIL\t")
    })
}

/// Whether a line of output is an exit status other than zero that a
/// command line printed: a few words ending in `exit`, `exit code`,
/// `exit status`, `exitcode` or `rc`, then `=` or `:`, then the number.
fn echoes_failed_exit(line: &str) -> bool {
    if line.len() > 80 {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    let Some((name, value)) = lower.rsplit_once(['=', ':']) else {
        return false;
    };
    let name = name.trim_end();
    let named = [
        "exit",
        "exit code",
        "exit status",
        "exitcode",
        "exit_code",
        "rc",
    ]
    .iter()
    .any(|label| {
        name.strip_suffix(label).is_some_and(|before| {
            before
                .chars()
                .next_back()
                .is_none_or(|character| !character.is_ascii_alphanumeric())
        })
    });
    named && value.trim().parse::<i64>().is_ok_and(|status| status != 0)
}

// ---------------------------------------------------------------------------
// Paths

/// The other names a workspace root goes by: a directory on a Windows
/// drive is `/mnt/c/…` to WSL, `/c/…` to Git Bash and `/cygdrive/c/…` to
/// Cygwin, and a directory inside WSL is reached from Windows as
/// `//wsl.localhost/<name>/…` or `//wsl$/<name>/…`. Roots are written with
/// `/`.
fn root_names(root: &str) -> Vec<String> {
    let root = root.trim_end_matches('/');
    let mut names = vec![root.to_owned()];
    let bytes = root.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = &root[2..];
        names.push(format!("/mnt/{drive}{rest}"));
        names.push(format!("/{drive}{rest}"));
        names.push(format!("/cygdrive/{drive}{rest}"));
    }
    let lower = root.to_ascii_lowercase();
    for host in ["//wsl.localhost/", "//wsl$/"] {
        if lower.starts_with(host)
            && let Some((name, rest)) = root[host.len()..].split_once('/')
        {
            names.push(format!("/{rest}"));
            names.push(format!("//wsl.localhost/{name}/{rest}"));
            names.push(format!("//wsl$/{name}/{rest}"));
        }
    }
    names
}

/// Whether a root is on a file system that does not tell `Build` from
/// `build`: a Windows drive, by any of its names, or a share.
fn root_ignores_case(root: &str) -> bool {
    let bytes = root.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || root.starts_with("//")
        || ["/mnt/", "/cygdrive/"].iter().any(|mount| {
            root.strip_prefix(mount).is_some_and(|rest| {
                rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    && matches!(rest.as_bytes().get(1), None | Some(b'/'))
            })
        })
}

/// A path as the workspace sees it: relative to a root when it is under one,
/// with `.` and `..` resolved lexically. A root is known by every name it
/// goes by ([`root_names`]), so a file of a project on a Windows drive is
/// the same file whether PowerShell, WSL or Git Bash names it.
pub fn normalize_path(path: &str, roots: &[String]) -> String {
    let path = path.trim().replace('\\', "/");
    let relative = roots
        .iter()
        .filter(|root| !root.is_empty())
        .flat_map(|root| {
            let ignore_case = root_ignores_case(root);
            root_names(root)
                .into_iter()
                .map(move |name| (name, ignore_case))
        })
        .find_map(|(root, ignore_case)| {
            let matches = path.len() >= root.len()
                && path.is_char_boundary(root.len())
                && if ignore_case {
                    path[..root.len()].eq_ignore_ascii_case(&root)
                } else {
                    path.starts_with(&root)
                };
            matches
                .then(|| &path[root.len()..])
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        })
        .unwrap_or(&path);
    let absolute = relative.starts_with('/') && relative.len() == path.len();
    // `//server/share/…`: the two slashes are part of the name.
    let share = absolute && relative.starts_with("//");
    let mut parts: Vec<&str> = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if share {
        format!("//{joined}")
    } else if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// What a write changes, where its path says so.
///
/// Only what can be told reliably is told. A temporary file outside the
/// workspace, the bookkeeping of the tools at work and build output the
/// project itself tells git to ignore are not the project's code: writing
/// one does not make an earlier test run say less about the code, and is
/// not work that needs a review. Everything else is [`Written::Source`],
/// including whatever merely looks unimportant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Written {
    /// The project's own files, or anything not told apart from them.
    Source,
    /// A temporary file outside the workspace: a script written to try
    /// something, a log.
    Scratch,
    /// Bookkeeping of the tools at work: a Ralph loop's task file, an
    /// agent's own notes and settings, the repository's `.git`.
    Bookkeeping,
    /// Output of a build or a test run that is not the project's to keep:
    /// git is told to ignore it, or it lies where the project tracks
    /// nothing.
    Generated,
}

impl Written {
    pub const fn is_source(self) -> bool {
        matches!(self, Self::Source)
    }
}

/// Directories at the top of a workspace that hold the state of a tool at
/// work on the project, not the project: the repository itself, GoshCoder's
/// and pi's, a Ralph loop's, and the coding agents'.
const BOOKKEEPING_DIRS: &[&str] = &[
    ".git",
    ".ralph",
    ".goshcoder",
    ".pi",
    ".muse",
    ".claude",
    ".codex",
    ".gemini",
    ".antigravity",
    ".agy",
    ".kiro",
    ".kimi",
    ".vibe",
    ".opencode",
    ".grok",
    ".devin",
    ".copilot",
];

/// Directory names build tools and test runners write their output under.
const GENERATED_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "obj",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".cache",
    ".parcel-cache",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".nox",
    ".venv",
    "venv",
    ".gradle",
    "coverage",
    "htmlcov",
    ".nyc_output",
    ".dart_tool",
    ".zig-cache",
    "zig-out",
    "_build",
    ".build",
    "logs",
];

/// File extensions of build and test output.
const GENERATED_EXTENSIONS: &[&str] = &[
    "log",
    "pyc",
    "pyo",
    "o",
    "class",
    "tsbuildinfo",
    "lcov",
    "gcda",
    "gcno",
    "profraw",
];

/// Whether a path reads as output of a build or a test run: it lies under a
/// directory such tools write to, or has such a file's extension. This alone
/// decides nothing, since a project may keep code under any name; it says
/// when asking git is worth it ([`Tracker::mark_generated`]).
pub fn looks_generated(path: &str) -> bool {
    generated_directory(path).is_some() || has_generated_extension(path)
}

/// Whether a file's name ends as build and test output does (`.log`, `.o`).
pub fn has_generated_extension(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let name = path.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && GENERATED_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

/// The directory of build output a path lies in, or is: the path up to and
/// including the first part named as such tools name theirs. `build` for
/// `build/out/run.log`, and for `build` itself.
pub fn generated_directory(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    let position = parts.iter().position(|part| {
        GENERATED_DIRS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(part))
    })?;
    Some(parts[..=position].join("/"))
}

/// Whether a relative path lies in the bookkeeping of a tool at work.
fn is_bookkeeping(path: &str) -> bool {
    let path = path.trim_start_matches("./");
    path.split('/')
        .next()
        .is_some_and(|top| BOOKKEEPING_DIRS.contains(&top))
}

/// Whether an absolute path lies in a temporary directory.
fn is_temporary(path: &str, scratch: &[String]) -> bool {
    const TEMPORARY: &[&str] = &[
        "/tmp/",
        "/var/tmp/",
        "/private/tmp/",
        "/private/var/tmp/",
        "/var/folders/",
        "/private/var/folders/",
        "/dev/shm/",
    ];
    if TEMPORARY.iter().any(|prefix| path.starts_with(prefix)) {
        return true;
    }
    // Windows: `C:/Users/…/AppData/Local/Temp/…`, by whatever name the
    // drive goes (`/mnt/c/…` to WSL), and `C:/Windows/Temp/…`.
    let lower = path.to_ascii_lowercase();
    if lower.contains("/appdata/local/temp/") || lower.contains("/windows/temp/") {
        return true;
    }
    // Inside WSL, reached from Windows: `//wsl.localhost/<name>/tmp/…`.
    for host in ["//wsl.localhost/", "//wsl$/"] {
        if let Some((_, inside)) = lower
            .strip_prefix(host)
            .and_then(|rest| rest.split_once('/'))
            && TEMPORARY
                .iter()
                .any(|prefix| format!("/{inside}").starts_with(prefix))
        {
            return true;
        }
    }
    scratch.iter().any(|directory| {
        if root_ignores_case(directory) {
            let directory_lower = directory.to_ascii_lowercase();
            lower
                .strip_prefix(directory_lower.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        } else {
            path.strip_prefix(directory.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

/// [`Written`] for a path as the workspace sees it ([`normalize_path`]):
/// relative inside the workspace, absolute outside it. `scratch` names this
/// machine's temporary directories beyond the usual ones, and `ignored` is
/// whether git said the path is not one the project keeps: it ignores it,
/// or the path is output in a place where the project tracks nothing.
pub fn written_kind(path: &str, scratch: &[String], ignored: bool) -> Written {
    let outside =
        path.starts_with('/') || path.starts_with("..") || path.as_bytes().get(1) == Some(&b':');
    if outside {
        return if is_temporary(path, scratch) {
            Written::Scratch
        } else {
            Written::Source
        };
    }
    if is_bookkeeping(path) {
        return Written::Bookkeeping;
    }
    if ignored && looks_generated(path) {
        return Written::Generated;
    }
    Written::Source
}

const CONTAINER_DIRS: &[&str] = &[
    "src",
    "lib",
    "app",
    "packages",
    "apps",
    "crates",
    "libs",
    "services",
    "modules",
    "pkg",
    "cmd",
    "internal",
    "components",
    "plugins",
];

const ANCILLARY_DIRS: &[&str] = &[
    "docs",
    "doc",
    "test",
    "tests",
    "spec",
    "specs",
    "__tests__",
    "examples",
    "example",
    "benches",
    "fixtures",
    "testdata",
    "scripts",
    ".github",
    ".vscode",
    ".goshcoder",
    ".pi",
];

/// The part of the project a file belongs to, as far as its path says.
///
/// A top-level directory is an area; under a container directory (`src/`,
/// `packages/`, …) the next level is. Root-level files, and the directories
/// that accompany code rather than divide it (tests, docs, examples), count
/// for nothing, so that "code plus its tests plus its docs" is one area.
pub fn subsystem_of(path: &str) -> Option<String> {
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    if parts.len() < 2 || parts[0] == ".." || path.starts_with('/') {
        return None;
    }
    let top = parts[0];
    if ANCILLARY_DIRS.contains(&top) {
        return None;
    }
    if CONTAINER_DIRS.contains(&top) && parts.len() >= 3 {
        if ANCILLARY_DIRS.contains(&parts[1]) {
            return None;
        }
        return Some(format!("{top}/{}", parts[1]));
    }
    Some(top.to_owned())
}

/// Whether a file declares the project's dependencies.
pub fn is_dependency_manifest(path: &str) -> bool {
    let name = basename(path);
    matches!(
        name,
        "Cargo.toml"
            | "package.json"
            | "go.mod"
            | "pyproject.toml"
            | "Pipfile"
            | "Gemfile"
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "composer.json"
            | "setup.py"
            | "setup.cfg"
            | "Package.swift"
            | "pubspec.yaml"
            | "mix.exs"
            | "deno.json"
    ) || (name.starts_with("requirements") && name.ends_with(".txt"))
        || name.ends_with(".csproj")
        || name.ends_with(".gemspec")
}

/// Matches a path against a glob: `*` within a path component, `**` across
/// them, `?` for one character. A pattern without a slash also matches the
/// file name alone, so `*.pem` protects a key anywhere.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    fn matches(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) if rest.first() == Some(&b'*') => {
                let rest = &rest[1..];
                let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                (0..=text.len()).any(|skip| {
                    (skip == 0 || skip == text.len() || text[skip - 1] == b'/' || rest.is_empty())
                        && matches(rest, &text[skip..])
                }) || (0..=text.len()).any(|skip| matches(rest, &text[skip..]))
            }
            Some((b'*', rest)) => (0..=text.len())
                .take_while(|skip| *skip == 0 || text[skip - 1] != b'/')
                .any(|skip| matches(rest, &text[skip..])),
            Some((b'?', rest)) => text
                .split_first()
                .is_some_and(|(first, tail)| *first != b'/' && matches(rest, tail)),
            Some((expected, rest)) => text
                .split_first()
                .is_some_and(|(first, tail)| first == expected && matches(rest, tail)),
        }
    }
    let pattern = pattern.trim().trim_start_matches("./");
    if pattern.is_empty() {
        return false;
    }
    let directory = pattern.strip_suffix('/');
    if let Some(directory) = directory {
        return path == directory
            || path
                .strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    matches(pattern.as_bytes(), path.as_bytes())
        || (!pattern.contains('/') && matches(pattern.as_bytes(), basename(path).as_bytes()))
        || path
            .strip_prefix(pattern)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a prompt asks, in so many words, for the advisor to be consulted.
///
/// A phrase list: it recognizes the ordinary ways of asking and nothing
/// subtler. Anything it misses still reaches the primary model, which is
/// told to consult whenever the user asks.
pub fn asks_for_advisor(prompt: &str) -> bool {
    let text = prompt.to_lowercase();
    if text.trim_start().starts_with('/') {
        return false;
    }
    let Some(position) = text.find("advisor").or_else(|| text.find("adviser")) else {
        return text.contains("second opinion") && !text.contains("no second opinion");
    };
    const NEGATIONS: &[&str] = &[
        "don't",
        "do not",
        "dont",
        "without",
        "no need",
        "skip the",
        "not consult",
        "never",
        "instead of",
        "ignore the",
    ];
    let start = text[..position]
        .char_indices()
        .rev()
        .nth(40)
        .map_or(0, |(index, _)| index);
    let before = &text[start..position];
    if NEGATIONS.iter().any(|negation| before.contains(negation)) {
        return false;
    }
    const ASKS: &[&str] = &[
        "consult",
        "ask ",
        "check with",
        "run it by",
        "run this by",
        "run that by",
        "past the advis",
        "by the advis",
        "from the advis",
        "have the advis",
        "let the advis",
        "get the advis",
        "use the advis",
        "with the advis",
        "advisor review",
        "advisor's opinion",
        "advisor's view",
        "advisor to review",
        "advisor to check",
        "advisor should",
        "second opinion",
    ];
    ASKS.iter().any(|ask| text.contains(ask))
}

// ---------------------------------------------------------------------------
// The tracker

#[derive(Clone, Debug, Eq, PartialEq)]
enum Call {
    /// Not a call the policy has anything to say about.
    Other,
    Edit {
        paths: Vec<String>,
    },
    Shell {
        command: String,
        shell: Shell,
    },
    SubmitPlan,
    RalphDone,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingRisk {
    risk: Risk,
    /// The operation, for the advisor and for the gate's message.
    operation: String,
    /// The advisor's verdict, when it was consulted and did not approve.
    verdict: Option<Status>,
}

#[derive(Clone, Debug, Default)]
struct Task {
    number: u64,
    /// Whether the next prompt continues this task instead of starting one.
    continues: bool,
    changes: u32,
    since_consult: u32,
    since_review: u32,
    reviewed: bool,
    /// Set when arbitration requires corrective work or additional verification;
    /// cleared only once fresh verification & review pass (or user overrides).
    arbitration_review_owed: bool,
    consultations: u32,
    requests: u32,
    planning_done: bool,
    subsystems: BTreeSet<String>,
    spread_done: bool,
    failures: BTreeMap<String, u32>,
    passed: BTreeSet<String>,
    regressed: BTreeSet<String>,
    regression: Option<String>,
    last_check_failed: bool,
    risks: BTreeMap<String, PendingRisk>,
    risks_cleared: BTreeSet<String>,
    /// Kinds of operation for which one revised form may pass: the advisor
    /// was consulted on the original, and its advice is often a variation.
    risk_allowance: BTreeSet<&'static str>,
    plan_reviewed: bool,
    ralph_changes: u32,
    ralph_scored: bool,
    ralph_stalled: u32,
    waiting: BTreeMap<Gate, String>,
    blocks_in_a_row: u32,
    final_nudged: bool,
    user_requested: bool,
    user_nudged: bool,
    last_status: Option<Status>,
    status_reported: bool,
    /// Decisions already put to the advisor: the evidence state each was
    /// asked on, and the consultation that answered it.
    asked: BTreeMap<String, (String, u64)>,
    /// Bumped by every recorded change to the workspace's files. A check or
    /// a review is current while the epoch is the one it was made at.
    epoch: u64,
    /// Successful edits to the plan file while planning.
    plan_edits: u64,
    checks: BTreeMap<String, Check>,
    check_runs: u32,
    /// Things the user said in this task: a later one can change what is
    /// required.
    requirements: u32,
    objection: Option<Objection>,
    rounds: u32,
    revise_total: u32,
    last_revise_epoch: Option<u64>,
    last_revise_checks: Option<u32>,
    last_revise_summary: Option<String>,
    last_response_stance: Option<Stance>,
    last_dispute_kind: Option<DisputeKind>,
    standoff: bool,
    /// Normalized target references of advisors that issued `revise` verdicts
    /// during the current unresolved revision streak (blocks self-arbitration).
    streak_advisors: BTreeSet<String>,
    /// True if an arbitrator acted as a substitute advisor and issued a `revise`
    /// verdict during the current unresolved streak.
    streak_substituted_by_arbitrator: bool,
    arbitrations: u32,
    disputes: BTreeMap<String, DisputeRecord>,
    reviewed_by: Option<u64>,
    /// The review a turn's end required could not rest on the evidence as
    /// it was, and the primary was sent back to bring it up to date.
    reverify: Option<Reverify>,
    /// Checks the primary started and left running, by the call that
    /// started them. None of them is a result yet.
    pending: BTreeMap<String, Pending>,
    /// Checks left running whose end nobody reported: neither a pass nor a
    /// failure, and said to be neither.
    unconfirmed: Vec<String>,
    /// Paths the project tells git to ignore, as far as anyone asked git.
    ignored: BTreeSet<String>,
}

/// A review refused because the evidence it would rest on is not ready,
/// and the primary sent back to put that right.
#[derive(Clone, Debug)]
struct Reverify {
    /// Times the application sent the primary back for stale evidence
    /// since a review last passed. A refusal of the primary's own request
    /// is not one, and neither is being told to wait for a check that is
    /// still running.
    attempts: u32,
    /// The evidence as it was at the last refusal.
    stamp: String,
    reason: String,
    /// Whether that refusal was for a check still running, as opposed to
    /// one that ran before the files last changed.
    running: bool,
    /// Times the application sent the primary back only to wait for a
    /// check that was still running. Bounded like `attempts`, and apart
    /// from it: past the bound a running check is no longer waited for,
    /// and the review is made with it reported as having no result.
    waits: u32,
    /// The evidence as it was when the application last sent the primary
    /// back: unchanged at the next turn's end, the primary did nothing
    /// about it, and asking again would be asking the same thing.
    sent: Option<String>,
}

/// Why a final review cannot rest on the evidence as it is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unready {
    pub reason: String,
    /// A check is still running: the thing to do is wait for it.
    pub running: bool,
}

/// Authoritative terminal outcome used when reconciling an unmonitored
/// external background job into [`Tracker`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackgroundReconcileOutcome {
    /// Trustworthy job-specific evidence confirmed the command exited 0.
    /// `reliable` is true only when the command's own exit code was not masked
    /// by an unguarded pipeline or trailing commands and no source edits
    /// happened after launch.
    Passed { reliable: bool },
    /// Trustworthy job-specific evidence confirmed the command failed.
    Failed,
    /// Authoritative stop/kill evidence confirmed the job was cancelled.
    Cancelled,
    /// Process inspection confirmed the job is no longer running, but its
    /// completion status could not be established; fresh verification is needed.
    Unverifiable,
}

/// A check that was started and is still running.
#[derive(Clone, Debug)]
struct Pending {
    signature: String,
    /// The files as they were when it started: what its result is about.
    epoch: u64,
    verifies: bool,
    exit_reliable: bool,
    /// Whether the primary has been told to wait for it.
    asked: bool,
}

/// Explicit structured ownership of a tracker pause so automated recovery paths
/// (provider failover vs pure scope-authorization resolution) can NEVER clear an
/// unrelated technical, standoff, or manual pause (B09, R6-02).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PauseOwner {
    #[default]
    None,
    ProviderOutage,
    ScopeEscalation(u64),
    Other,
}

/// Follows one session's tasks and decides when a consultation is due.
#[derive(Clone, Debug)]
pub struct Tracker {
    rules: Rules,
    limits: Limits,
    arbitration_limits: ArbitrationLimits,
    roots: Vec<String>,
    planning: bool,
    running: bool,
    paused: Option<String>,
    pause_owner: PauseOwner,
    session_requests: u32,
    session_arbitrations: u32,
    overrides: u32,
    /// Whether the primary is a coding agent GoshCoder drives: it cannot
    /// consult the advisor, so what is required is asked for it.
    driven: bool,
    /// The pause the user has been told of at the end of a run.
    pause_said: Option<String>,
    /// Temporary directories of this machine beyond the usual ones.
    scratch: Vec<String>,
    task: Task,
}

impl Tracker {
    pub fn new(rules: Rules, limits: Limits) -> Self {
        Self {
            rules,
            limits,
            arbitration_limits: ArbitrationLimits::default(),
            roots: Vec::new(),
            planning: false,
            running: false,
            paused: None,
            pause_owner: PauseOwner::None,
            session_requests: 0,
            session_arbitrations: 0,
            overrides: 0,
            driven: false,
            pause_said: None,
            scratch: Vec::new(),
            task: Task {
                number: 0,
                ..Task::default()
            },
        }
    }

    /// Configures arbitration budgets for this tracker.
    pub fn set_arbitration_limits(&mut self, limits: ArbitrationLimits) {
        self.arbitration_limits = limits;
    }

    /// Says whether the primary is a coding agent GoshCoder drives. What
    /// the user is told about a consultation that was not had depends on
    /// who was to ask for it.
    pub fn set_driven(&mut self, driven: bool) {
        self.driven = driven;
    }

    /// This machine's temporary directories, beyond `/tmp` and the like: a
    /// file written there, outside the workspace, is not the project's.
    pub fn set_scratch_dirs(&mut self, directories: Vec<String>) {
        self.scratch = directories
            .into_iter()
            .map(|directory| {
                directory
                    .replace('\\', "/")
                    .trim_end_matches('/')
                    .to_owned()
            })
            .filter(|directory| !directory.is_empty())
            .collect();
    }

    /// Records that `path` is not a file the project keeps: git ignores
    /// it, or it is output where the project tracks nothing. Asked of git
    /// by the caller, and only for a path that already reads as build
    /// output ([`looks_generated`]).
    pub fn mark_generated(&mut self, path: &str) {
        let path = normalize_path(path, &self.roots);
        if self.task.ignored.len() >= MAX_TRACKED_KEYS
            && !self.task.ignored.contains(&path)
            && let Some(first) = self.task.ignored.first().cloned()
        {
            self.task.ignored.remove(&first);
        }
        self.task.ignored.insert(path);
    }

    /// `path` as the workspace sees it, when it lies inside the workspace:
    /// the path to ask git about.
    pub fn project_path(&self, path: &str) -> Option<String> {
        let path = normalize_path(path, &self.roots);
        let outside = path.is_empty()
            || path.starts_with('/')
            || path.starts_with("..")
            || path.as_bytes().get(1) == Some(&b':');
        (!outside).then_some(path)
    }

    /// What a write to `path` changes, as far as that can be told.
    pub fn written(&self, path: &str) -> Written {
        let path = normalize_path(path, &self.roots);
        written_kind(&path, &self.scratch, self.task.ignored.contains(&path))
    }

    /// The workspace roots, so absolute paths are read as project paths.
    pub fn set_roots(&mut self, roots: Vec<String>) {
        // Compared against paths whose separators are already `/`, so a
        // Windows workspace (`C:\work\repo`) has to be written the same way.
        self.roots = roots
            .into_iter()
            .map(|root| root.replace('\\', "/"))
            .collect();
    }

    /// Applies changed settings. Gates whose trigger was switched off stop
    /// waiting, and a pause is lifted so the new settings get their chance.
    pub fn configure(&mut self, rules: Rules, limits: Limits) {
        self.rules = rules;
        self.limits = limits;
        self.paused = None;
        self.task.blocks_in_a_row = 0;
        if self.task.standoff {
            // Raising the limit reopens the exchange; anything else leaves
            // the decision with the user.
            if self.task.rounds < self.limits.revision_rounds {
                self.task.standoff = false;
            } else {
                self.paused = Some(standoff_reason(self.task.rounds));
            }
        }
        let rules = self.rules.clone();
        self.task.waiting.retain(|gate, _| enabled(&rules, *gate));
        if !self.rules.triggers.high_risk {
            self.task.risks.clear();
        }
    }

    /// Forgets the task and the session's counts.
    pub fn reset(&mut self) {
        let number = self.task.number;
        self.task = Task {
            number,
            ..Task::default()
        };
        self.session_requests = 0;
        self.session_arbitrations = 0;
        self.overrides = 0;
        self.paused = None;
    }

    /// Whether the session is in the Planner's planning phase, where the
    /// only file being written is the plan.
    pub fn set_planning(&mut self, planning: bool) {
        self.planning = planning;
    }

    // -- Task boundaries ---------------------------------------------------

    /// A run started from a prompt. It is a new task unless the previous
    /// run stopped part-way (interrupted, failed, or held at a gate).
    pub fn begin_run(&mut self, prompt: &str) {
        if !self.task.continues {
            self.task = Task {
                number: self.task.number + 1,
                ..Task::default()
            };
        }
        self.task.continues = false;
        self.running = true;
        self.user_spoke();
        if asks_for_advisor(prompt) {
            self.task.user_requested = true;
            self.task.user_nudged = false;
        }
    }

    /// New work that did not come from the user begins: a mission's next
    /// assignment. What was run and changed for the last one says nothing
    /// about it.
    pub fn begin_assignment(&mut self) {
        self.task = Task {
            number: self.task.number + 1,
            ..Task::default()
        };
        self.paused = None;
        self.pause_owner = PauseOwner::None;
    }

    /// The user said something in this task. That can change what is
    /// required, and it is how a disagreement between the two models, or a
    /// question the advisor escalated, gets settled: by the user.
    fn user_spoke(&mut self) {
        self.task.requirements += 1;
        self.task.rounds = 0;
        self.task.revise_total = 0;
        self.task.streak_advisors.clear();
        self.task.streak_substituted_by_arbitrator = false;
        self.task.last_revise_epoch = None;
        self.task.last_revise_checks = None;
        self.task.last_revise_summary = None;
        self.task.last_response_stance = None;
        // What the user says can change what is required, so what a turn's
        // end asks for is asked afresh.
        self.task.reverify = None;
        self.task.final_nudged = false;
        if self.task.standoff {
            self.task.standoff = false;
            self.task.objection = None;
            self.paused = None;
            self.pause_owner = PauseOwner::None;
            self.task.blocks_in_a_row = 0;
        }
        if self
            .task
            .objection
            .as_ref()
            .is_some_and(|objection| objection.status == Status::Escalate)
        {
            self.task.objection = None;
        }
    }

    /// A run started without a new prompt (a retry, a continuation): the
    /// task goes on.
    pub fn resume_run(&mut self) {
        self.task.continues = false;
        self.running = true;
    }

    /// The user said something while a run was under way.
    pub fn user_message(&mut self, text: &str) {
        self.user_spoke();
        if asks_for_advisor(text) {
            self.task.user_requested = true;
            self.task.user_nudged = false;
        }
    }

    /// The assistant finished a turn without calling a tool, so the run is
    /// about to end. Returns a message to keep it going for a consultation
    /// the policy still requires. Each is asked for once per task.
    pub fn end_of_turn(&mut self) -> Option<String> {
        self.end_of_turn_need().map(|(_, message)| message)
    }

    /// [`Self::end_of_turn`], with what the consultation is needed for: a
    /// primary that cannot consult the advisor itself has it done for it.
    pub fn end_of_turn_need(&mut self) -> Option<(Need, String)> {
        if self.paused.is_some() {
            return None;
        }
        // Sent back for evidence a review can rest on, the primary came
        // back with the evidence as it was: asking again would be asking
        // the same thing. What is owed is said when the run ends. (A
        // refusal of a request the primary made itself is not that: it
        // has not been sent back yet.)
        let stamp = self.evidence_stamp();
        if self
            .task
            .reverify
            .as_ref()
            .is_some_and(|reverify| reverify.sent.as_deref() == Some(stamp.as_str()))
        {
            return None;
        }
        if self.task.user_requested && self.task.consultations == 0 && !self.task.user_nudged {
            self.task.user_nudged = true;
            if self.admissible().is_ok() {
                let reason =
                    "the user asked for the advisor and no consultation has happened".to_owned();
                self.task.waiting.insert(Gate::UserRequest, reason);
                return Some((
                    Need::UserRequest,
                    format!(
                        "{GATE_PREFIX}: the user asked for the advisor to be consulted, and this task has not consulted it.\nCall {TOOL_NAME} now with the question the user wanted reviewed, then report the advice and what you did with it."
                    ),
                ));
            }
        }
        if self.rules.triggers.response
            && let Some(objection) = self.task.objection.as_mut()
            && objection.status == Status::Revise
            && !objection.nudged
        {
            objection.nudged = true;
            return Some((
                Need::Objection,
                format!(
                    "{GATE_PREFIX}: consultation #{} ended in `revise` and it has not been answered: {}\nBefore you finish, either consult the advisor again with the corrected approach, or record what you are doing about it with {RESPONSE_TOOL_NAME}: `adopt` and what you are changing, or `reject` (or `adopt_partly`) with your justification.",
                    objection.consultation,
                    clip(&objection.summary, 300)
                ),
            ));
        }
        // An objection that is still open comes first: reviewing work again
        // before the last review was answered would spend a request on the
        // same disagreement.
        let unanswered = self.rules.triggers.response && self.task.objection.is_some();
        if self.final_review_due() && !self.task.final_nudged && !unanswered {
            self.task.final_nudged = true;
            let reason = match self.task.reviewed_by {
                Some(review) if self.task.reviewed => format!(
                    "files changed after final review #{review}, so it no longer covers the work"
                ),
                Some(review) => format!(
                    "final review #{review} asked for changes and the work has not been reviewed since"
                ),
                None => format!(
                    "the task made {} file-changing call{} and has had no final review",
                    self.task.changes,
                    if self.task.changes == 1 { "" } else { "s" }
                ),
            };
            if let Err(limit) = self.admissible() {
                self.paused = Some(format!(
                    "A final review is required, but {}.",
                    limit.message()
                ));
                self.task.waiting.insert(Gate::FinalReview, reason);
                return None;
            }
            self.task.waiting.insert(Gate::FinalReview, reason.clone());
            let stale = self
                .stale_verification()
                .map(|problem| format!(" First: {problem}"))
                .unwrap_or_default();
            // Asked for after a refusal on the evidence, this is the
            // application sending a model back for it: counted, and
            // bounded. (A coding agent is sent back where the review is
            // made on its behalf, and counted there.)
            if !self.driven {
                self.count_send_back(stamp);
            }
            return Some((
                Need::FinalReview,
                format!(
                    "{GATE_PREFIX}: a final review is required before this task is reported complete: {reason}.{stale}\nCall {TOOL_NAME} with category `final_verification`: say what was asked, what you changed, and the test or build evidence you actually have, including anything that failed or was not run. Then deal with what the advisor finds, or record why you did not.",
                ),
            ));
        }
        None
    }

    /// The run ended. Returns what the user should be told about advice
    /// that was required and not had, or given and possibly not acted on.
    pub fn end_run(&mut self, clean: bool) -> Vec<String> {
        self.running = false;
        let mut notices = Vec::new();
        // A final review the policy requires, which was asked for on the
        // primary's behalf or refused on the evidence, and was not made. The
        // task is not over: the next message goes on with it, and its end
        // asks for the review again. (A model that was to ask for one itself
        // and did not is reported, and its next task starts clean, as
        // before.)
        let mut owed = false;
        if clean && self.paused.is_none() {
            // Why a review that was asked for was not made, when it was
            // refused on the evidence.
            let refused = self.task.reverify.as_ref().map(|reverify| {
                let sent_back = reverify.attempts.min(MAX_EVIDENCE_RETRIES);
                match sent_back {
                    // Refused when it asked, and it went no further.
                    0 => format!(
                        "{} The primary model was told so when the review was asked for, and ended its turn with the evidence as it was.",
                        reverify.reason
                    ),
                    _ => format!(
                        "{} The primary model was sent back {} to bring the evidence up to date.",
                        reverify.reason,
                        if sent_back == 1 {
                            "once".to_owned()
                        } else {
                            format!("{sent_back} times")
                        }
                    ),
                }
            });
            if self.task.waiting.remove(&Gate::FinalReview).is_some() && self.final_review_due() {
                owed = refused.is_some() || self.driven;
                notices.push(match &refused {
                    Some(why) => format!(
                        "A final review is still required for this task, and it was not made: {why} Your next message goes on with this task; once the evidence is current, the review is asked for again, or run /advisor consult to ask for it yourself."
                    ),
                    None if self.driven => "The policy requires a final review of this work, and it has not been made. Your next message goes on with this task, or run /advisor consult to ask for the review yourself.".to_owned(),
                    None => "The policy required a final review, and the primary model finished without one. Run /advisor consult to get it yourself.".to_owned(),
                });
            }
            if self.task.waiting.remove(&Gate::UserRequest).is_some() {
                notices.push(match &refused {
                    Some(why) => format!(
                        "You asked for the advisor in this task, and the consultation was not made: {why} Run /advisor consult to ask it directly."
                    ),
                    None if self.driven => "You asked for the advisor in this task, and it has not been consulted. Run /advisor consult to ask it directly.".to_owned(),
                    None => "You asked for the advisor, and the primary model did not consult it. Run /advisor consult to ask it directly.".to_owned(),
                });
            }
            if !self.task.status_reported
                && let Some(objection) = &self.task.objection
            {
                self.task.status_reported = true;
                notices.push(match objection.status {
                    Status::Escalate => format!(
                        "The advisor recommends that you decide this (#{}): {} Your reply settles it.",
                        objection.consultation,
                        clip(&objection.summary, 300)
                    ),
                    _ => format!(
                        "The advisor's recommendation in #{} was `{}`, and the primary model finished without answering it: {} /advisor history shows the advice.",
                        objection.consultation,
                        objection.status.as_str(),
                        clip(&objection.summary, 300)
                    ),
                });
            }
        }
        // A pause that began where no tool call could be refused (a review
        // due at the end of an agent's turn, with the limit reached) has
        // been said to nobody: the primary is an agent and is not told to
        // tell the user. Said here, once for each reason.
        if self.driven
            && let Some(reason) = self.paused.clone()
            && self.pause_said.as_deref() != Some(reason.as_str())
        {
            notices.push(format!(
                "The advisor is paused: {reason} Nothing more is asked of it until you decide: /advisor retry asks again, /advisor override allows what is waiting once, and the limits are set in /advisor."
            ));
            self.pause_said = Some(reason);
        }
        if self.paused.is_none() {
            self.pause_said = None;
        }
        self.task.continues = !clean
            || owed
            || self.paused.is_some()
            || self.task.objection.is_some()
            || self.task.waiting.keys().any(|gate| gate.blocks_tools());
        notices
    }

    // -- Tool calls --------------------------------------------------------

    fn classify(&self, name: &str, arguments: &BTreeMap<String, Value>) -> Call {
        let text = |key: &str| {
            arguments
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        match name {
            WRITE_TOOL | EDIT_TOOL => {
                let mut paths = Vec::new();
                let primary = normalize_path(text("path"), &self.roots);
                if !primary.is_empty() {
                    paths.push(primary);
                }
                if let Some(files) = arguments.get("files").and_then(Value::as_array) {
                    for file in files.iter().filter_map(Value::as_str) {
                        let normalized = normalize_path(file, &self.roots);
                        if !normalized.is_empty() && !paths.contains(&normalized) {
                            paths.push(normalized);
                        }
                    }
                }
                if paths.is_empty() {
                    paths.push(String::new());
                }
                Call::Edit { paths }
            }
            SHELL_TOOL => {
                let command = text("command").to_owned();
                let mut shell = analyze_shell(&command);
                // Every file it changes is named on the line, and none of
                // them is the project's code: a log under build output, a
                // temporary script. Then it changed nothing that an
                // earlier check ran on, and is not a command that rewrites
                // the code.
                if shell.mutating
                    && !shell.opaque
                    && shell
                        .writes
                        .iter()
                        .all(|target| !self.changes_code(&normalize_path(target, &self.roots)))
                {
                    shell.mutating = false;
                }
                Call::Shell { command, shell }
            }
            SUBMIT_PLAN_TOOL => Call::SubmitPlan,
            RALPH_DONE_TOOL => Call::RalphDone,
            _ => Call::Other,
        }
    }

    /// The risk an edit to this path carries, with the signature under
    /// which a consultation about it is remembered.
    fn edit_risk(&self, path: &str) -> Option<(String, Risk)> {
        if self
            .rules
            .protected_paths
            .iter()
            .any(|pattern| glob_matches(pattern, path))
        {
            return Some((
                format!("protected:{path}"),
                Risk {
                    kind: "protected-path",
                    what: "changes a path you marked as protected",
                },
            ));
        }
        is_dependency_manifest(path).then(|| {
            (
                format!("manifest:{path}"),
                Risk {
                    kind: "dependency-manifest",
                    what: "changes a dependency manifest",
                },
            )
        })
    }

    /// Decides whether a tool call may run. A call that is allowed is
    /// counted here, at the gate, so calls running in parallel cannot all
    /// slip under a threshold together.
    pub fn before_tool(&mut self, name: &str, arguments: &BTreeMap<String, Value>) -> Decision {
        let call = self.classify(name, arguments);
        let (changes_files, risk, operation) = match &call {
            Call::Other => return Decision::Allow,
            // While planning, the Planner confines edits to the plan file.
            Call::Edit { .. } if self.planning => return Decision::Allow,
            // A write to a temporary file, to a tool's own bookkeeping or
            // to build output is not a change to the code. A risk the path
            // carries is a risk all the same.
            Call::Edit { paths } => (
                paths.iter().any(|path| self.changes_code(path)),
                paths.iter().find_map(|path| self.edit_risk(path)),
                format!("{name} {}", paths.join(", ")),
            ),
            Call::Shell { command, shell } => {
                if !shell.mutating && shell.risk.is_none() {
                    return Decision::Allow;
                }
                let signature = command.split_whitespace().collect::<Vec<_>>().join(" ");
                (
                    shell.mutating,
                    shell
                        .risk
                        .clone()
                        .map(|risk| (format!("shell:{signature}"), risk)),
                    format!("`{}`", clip(&signature, 200)),
                )
            }
            Call::SubmitPlan | Call::RalphDone => (false, None, name.to_owned()),
        };
        if let Some(reason) = &self.paused {
            return Decision::Pause {
                message: pause_message(reason),
            };
        }
        if self.rules.triggers.response
            && let Some(objection) = self.task.objection.clone()
        {
            self.task.blocks_in_a_row += 1;
            if self.task.blocks_in_a_row > MAX_BLOCKS_IN_A_ROW {
                let reason = format!(
                    "The primary model attempted gated operations {} times in a row without answering the advisor's recommendation in #{}.",
                    self.task.blocks_in_a_row, objection.consultation
                );
                self.paused = Some(reason.clone());
                return Decision::Pause {
                    message: pause_message(&reason),
                };
            }
            return Decision::Block {
                gates: vec![Gate::Objection],
                message: objection_message(name, &objection),
            };
        }

        let triggers = self.rules.triggers;
        let thresholds = self.rules.thresholds;
        let mut due: Vec<(Gate, String)> = Vec::new();
        let mut allowance_used = None;
        if triggers.high_risk
            && let Some((signature, risk)) = &risk
            && !self.task.risks_cleared.contains(signature)
        {
            if self.task.risk_allowance.contains(risk.kind) {
                allowance_used = Some((signature.clone(), risk.kind));
            } else {
                let verdict = self
                    .task
                    .risks
                    .get(signature)
                    .and_then(|pending| pending.verdict);
                let reason = match verdict {
                    Some(status) => format!(
                        "{operation} {} and needs the advisor's approval; its recommendation was `{}`, not `proceed`. Revise the operation and consult again, or ask the user to override",
                        risk.what,
                        status.as_str()
                    ),
                    None => format!("{operation} {}", risk.what),
                };
                self.task.risks.insert(
                    signature.clone(),
                    PendingRisk {
                        risk: risk.clone(),
                        operation: operation.clone(),
                        verdict,
                    },
                );
                due.push((Gate::HighRisk, reason));
            }
        }
        if changes_files {
            if triggers.debugging
                && let Some((command, count)) = self.worst_streak()
                && count >= thresholds.failure_streak
            {
                due.push((
                    Gate::Debugging,
                    format!("`{command}` has failed {count} times in a row"),
                ));
            }
            if triggers.regression
                && let Some(command) = &self.task.regression
            {
                due.push((
                    Gate::Regression,
                    format!("`{command}` passed earlier in this task and now fails"),
                ));
            }
            if triggers.planning
                && !self.task.planning_done
                && self.task.changes + 1 >= thresholds.substantial_edits
            {
                due.push((
                    Gate::Planning,
                    format!(
                        "this would be file-changing call {} of the task, and no consultation has taken place",
                        self.task.changes + 1
                    ),
                ));
            }
            if triggers.multi_subsystem && !self.task.spread_done {
                let mut areas = self.task.subsystems.clone();
                if let Call::Edit { paths } = &call {
                    for path in paths {
                        if let Some(area) = subsystem_of(path) {
                            areas.insert(area);
                        }
                    }
                }
                if areas.len() as u32 >= thresholds.subsystem_spread {
                    due.push((
                        Gate::MultiSubsystem,
                        format!(
                            "the task's edits now reach {} areas of the project ({})",
                            areas.len(),
                            areas.into_iter().collect::<Vec<_>>().join(", ")
                        ),
                    ));
                }
            }
            if triggers.stage_checkpoint
                && self.task.planning_done
                && self.task.since_consult >= thresholds.stage_interval
            {
                due.push((
                    Gate::StageCheckpoint,
                    format!(
                        "{} file-changing calls since the last consultation",
                        self.task.since_consult
                    ),
                ));
            }
        }
        match call {
            Call::SubmitPlan if triggers.plan_review && !self.task.plan_reviewed => {
                due.push((
                    Gate::PlanReview,
                    "the plan has not been reviewed by the advisor since it was last changed"
                        .to_owned(),
                ));
            }
            Call::RalphDone => {
                if !self.task.ralph_scored {
                    self.task.ralph_scored = true;
                    if self.task.ralph_changes == 0 || self.task.last_check_failed {
                        self.task.ralph_stalled += 1;
                    } else {
                        self.task.ralph_stalled = 0;
                    }
                }
                if triggers.ralph_checkpoint && self.task.ralph_stalled >= thresholds.ralph_stall {
                    due.push((
                        Gate::RalphCheckpoint,
                        format!(
                            "{} Ralph iteration(s) in a row ended without progress (no file changes, or the last check failed)",
                            self.task.ralph_stalled
                        ),
                    ));
                }
            }
            _ => {}
        }

        if due.is_empty() {
            if let Some((signature, kind)) = allowance_used {
                self.task.risk_allowance.remove(kind);
                self.task.risks_cleared.insert(signature);
            }
            self.admit_call(&call, changes_files);
            return Decision::Allow;
        }
        for (gate, reason) in &due {
            self.task.waiting.insert(*gate, reason.clone());
        }
        if let Err(limit) = self.admissible() {
            let reason = format!(
                "A consultation is required ({}), but {}.",
                due.iter()
                    .map(|(gate, _)| gate.title().to_lowercase())
                    .collect::<Vec<_>>()
                    .join(", "),
                limit.message()
            );
            self.paused = Some(reason.clone());
            return Decision::Pause {
                message: pause_message(&reason),
            };
        }
        self.task.blocks_in_a_row += 1;
        if self.task.blocks_in_a_row > MAX_BLOCKS_IN_A_ROW {
            let reason = format!(
                "The primary model attempted gated operations {} times in a row without consulting the advisor.",
                self.task.blocks_in_a_row
            );
            self.paused = Some(reason.clone());
            return Decision::Pause {
                message: pause_message(&reason),
            };
        }
        let category = due[0].0.category().as_str();
        let reasons = due
            .iter()
            .map(|(gate, reason)| format!("- {}: {reason}.", gate.title()))
            .collect::<Vec<_>>()
            .join("\n");
        Decision::Block {
            gates: due.iter().map(|(gate, _)| *gate).collect(),
            message: format!(
                "{GATE_PREFIX}: `{name}` was not run. The advisor policy requires a consultation first:\n{reasons}\nCall {TOOL_NAME} (category `{category}`) with what you intend and the evidence you have, weigh the answer, then retry this call or change course. Do not route around the gate with a different tool. If the advisor cannot be reached, stop and tell the user: they can retry, allow this once with /advisor override, or turn the advisor off."
            ),
        }
    }

    /// Records a call that ran outside GoshCoder's own tools: a coding agent
    /// GoshCoder drives made it, under its own approvals. It could not have
    /// been held, so nothing is asked of it. It is counted as the work it
    /// was, so that what follows (a final review, checks gone stale) is
    /// judged on what really happened.
    pub fn observe_call(
        &mut self,
        name: &str,
        arguments: &BTreeMap<String, Value>,
        is_error: bool,
        output: &str,
    ) {
        self.note_ungated(name, arguments);
        self.after_tool(name, arguments, is_error, output);
    }

    /// Counts a call that goes ahead without asking the policy: one a coding
    /// agent has made already, or one of a mission's Coder, whose work the
    /// mission has reviewed itself.
    pub fn note_ungated(&mut self, name: &str, arguments: &BTreeMap<String, Value>) {
        let call = self.classify(name, arguments);
        let changes_files = match &call {
            Call::Edit { paths } => {
                !self.planning && paths.iter().any(|path| self.changes_code(path))
            }
            Call::Shell { shell, .. } => shell.mutating,
            _ => false,
        };
        self.admit_call(&call, changes_files);
    }

    /// Whether a write to this path (already as the workspace sees it) is
    /// a change to the project's code, as opposed to a temporary file, a
    /// tool's bookkeeping or build output. Anything that cannot be told
    /// apart from code is code.
    fn changes_code(&self, path: &str) -> bool {
        written_kind(path, &self.scratch, self.task.ignored.contains(path)).is_source()
    }

    /// Records a check a coding agent started and left running: it moved
    /// the command to the background and went on. That is not a result, and
    /// is not counted as one. The call is counted as the work it was.
    pub fn observe_background_start(
        &mut self,
        id: &str,
        name: &str,
        arguments: &BTreeMap<String, Value>,
    ) {
        let call = self.classify(name, arguments);
        let Call::Shell { shell, .. } = &call else {
            return;
        };
        let shell = shell.clone();
        self.admit_call(&call, shell.mutating);
        if shell.mutating {
            // Whatever it rewrites, it has begun to.
            self.task.epoch += 1;
        }
        let Some(signature) = shell.signature else {
            return;
        };
        self.task.pending.insert(
            id.to_owned(),
            Pending {
                signature,
                epoch: self.task.epoch,
                verifies: !shell.mutating,
                exit_reliable: shell.exit_reliable,
                asked: false,
            },
        );
    }

    /// Records how a check that was left running ended. Its result is about
    /// the files as they were when it started: a file changed while it ran
    /// makes it stale like any other. `confirmed` is false when nobody
    /// reported its end (the wait for it was given up): then it is recorded
    /// as neither a pass nor a failure.
    pub fn observe_background_end(
        &mut self,
        id: &str,
        confirmed: bool,
        failed: bool,
        output: &str,
    ) {
        let Some(pending) = self.task.pending.remove(id) else {
            return;
        };
        if !confirmed {
            if !self.task.unconfirmed.contains(&pending.signature) {
                self.task.unconfirmed.push(pending.signature);
            }
            return;
        }
        self.task
            .unconfirmed
            .retain(|signature| *signature != pending.signature);
        let failed = failed || (!pending.exit_reliable && output_reports_failure(output));
        self.record_check(
            pending.signature,
            failed,
            pending.exit_reliable,
            pending.epoch,
            pending.verifies,
        );
    }

    /// Whether a check the primary left running has not reported its end.
    pub fn background_pending(&self) -> bool {
        !self.task.pending.is_empty()
    }

    /// Reconciles a previously started background job once trustworthy external
    /// evidence establishes its terminal state (or confirms it is no longer
    /// running and unverifiable).
    ///
    /// Never fabricates a passing verification check when `outcome` is
    /// `Cancelled`, `Unverifiable`, or `Passed { reliable: false }`.
    pub fn reconcile_background_job(
        &mut self,
        tool_call_id: Option<&str>,
        command: &str,
        outcome: BackgroundReconcileOutcome,
    ) -> bool {
        self.reconcile_background_job_at_epoch(tool_call_id, command, outcome, None)
    }

    /// Reconciles a previously started background job while honoring an
    /// explicit launch `fallback_epoch` when no in-memory `Pending` entry
    /// exists (for example after a process restart), so edits made after job
    /// launch keep the check stale rather than fabricating a fresh pass.
    pub fn reconcile_background_job_at_epoch(
        &mut self,
        tool_call_id: Option<&str>,
        command: &str,
        outcome: BackgroundReconcileOutcome,
        fallback_epoch: Option<u64>,
    ) -> bool {
        let shell = analyze_shell(command);
        let target_sig = shell.signature.clone();
        let mut removed = Vec::new();
        if let Some(id) = tool_call_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some(p) = self.task.pending.remove(id)
        {
            removed.push(p);
        }
        if removed.is_empty()
            && let Some(ref sig) = target_sig
        {
            let matching_ids: Vec<String> = self
                .task
                .pending
                .iter()
                .filter(|(_, p)| p.signature == *sig)
                .map(|(k, _)| k.clone())
                .collect();
            for id in matching_ids {
                if let Some(p) = self.task.pending.remove(&id) {
                    removed.push(p);
                }
            }
        }
        let changed = !removed.is_empty();
        if self.task.pending.is_empty()
            && self
                .task
                .reverify
                .as_ref()
                .is_some_and(|reverify| reverify.running)
        {
            self.task.reverify = None;
        }
        let first_pending = removed.into_iter().next();
        let sig = first_pending
            .as_ref()
            .map(|p| p.signature.clone())
            .or(target_sig);
        let epoch = first_pending.as_ref().map_or_else(
            || {
                fallback_epoch
                    .unwrap_or(self.task.epoch)
                    .min(self.task.epoch)
            },
            |p| p.epoch,
        );
        let verifies = first_pending
            .as_ref()
            .map_or(!shell.mutating, |p| p.verifies);
        match outcome {
            BackgroundReconcileOutcome::Cancelled => {
                // Cancelled job is no longer running; do not mark passed or failed.
                changed
            }
            BackgroundReconcileOutcome::Unverifiable => {
                if let Some(s) = sig
                    && !self.task.unconfirmed.contains(&s)
                {
                    self.task.unconfirmed.push(s);
                }
                changed
            }
            BackgroundReconcileOutcome::Failed => {
                if let Some(s) = sig {
                    self.task.unconfirmed.retain(|u| *u != s);
                    self.record_check(s, true, true, epoch, verifies);
                    return true;
                }
                changed
            }
            BackgroundReconcileOutcome::Passed { reliable } => {
                if let Some(s) = sig {
                    self.task.unconfirmed.retain(|u| *u != s);
                    if reliable {
                        self.record_check(s, false, true, epoch, verifies);
                        return true;
                    }
                    // Piped/unreliable exit 0: job finished, NOT a reliable pass.
                    if !self.task.unconfirmed.contains(&s) {
                        self.task.unconfirmed.push(s);
                    }
                }
                changed
            }
        }
    }

    /// Records the result of a fresh GoshCoder-monitored verification process
    /// (with directly observed OS exit status) at the current workspace epoch.
    pub fn record_monitored_verification_result(
        &mut self,
        command: &str,
        passed: bool,
        exit_reliable: bool,
    ) {
        self.record_monitored_verification_result_at_epoch(command, passed, exit_reliable, None);
    }

    /// Records the result of a GoshCoder-monitored verification process at its
    /// captured `launch_epoch` (clamped to `self.task.epoch`) so edits made
    /// after launch preserve staleness instead of fabricating a fresh pass.
    pub fn record_monitored_verification_result_at_epoch(
        &mut self,
        command: &str,
        passed: bool,
        exit_reliable: bool,
        launch_epoch: Option<u64>,
    ) {
        let shell = analyze_shell(command);
        let signature = shell
            .signature
            .unwrap_or_else(|| command.trim().chars().take(64).collect());
        self.task.unconfirmed.retain(|u| *u != signature);
        self.task
            .pending
            .retain(|_, pending| pending.signature != signature);
        if self.task.pending.is_empty()
            && self
                .task
                .reverify
                .as_ref()
                .is_some_and(|reverify| reverify.running)
        {
            self.task.reverify = None;
        }
        let epoch = launch_epoch.map_or(self.task.epoch, |e| e.min(self.task.epoch));
        self.record_check(signature, !passed, exit_reliable, epoch, true);
    }

    /// Descriptions of currently running background verification workloads.
    pub fn pending_check_descriptions(&self) -> Vec<String> {
        self.task
            .pending
            .values()
            .map(|p| format!("background check running: {}", p.signature))
            .collect()
    }

    /// Whether the tracker holds a fresh (current workspace epoch), reliable,
    /// verifying passing check whose signature covers `command`.
    pub fn has_fresh_passing_check_matching(&self, command: &str) -> bool {
        let Some(target_sig) = analyze_shell(command).signature else {
            return false;
        };
        self.task.checks.iter().any(|(sig, check)| {
            check.verifies
                && check.passed
                && check.reliable
                && self.task.epoch.saturating_sub(check.epoch) == 0
                && same_check_signature(sig, &target_sig)
        })
    }

    fn record_check(
        &mut self,
        signature: String,
        failed: bool,
        exit_reliable: bool,
        epoch: u64,
        verifies: bool,
    ) {
        self.task.check_runs += 1;
        let streak = if failed {
            self.task.failures.get(&signature).copied().unwrap_or(0) + 1
        } else {
            0
        };
        if !failed && verifies && exit_reliable {
            let matching_prior: Vec<String> = self
                .task
                .checks
                .iter()
                .filter(|(old_sig, check)| {
                    *old_sig != &signature
                        && !check.passed
                        && same_check_signature(&signature, old_sig)
                })
                .map(|(old_sig, _)| old_sig.clone())
                .collect();
            // `build && test` failed as one line, and each part has passed on
            // its own since: the line has nothing left to say.
            let now = epoch;
            let passes_now: Vec<&str> = self
                .task
                .checks
                .iter()
                .filter(|(_, check)| {
                    check.passed && check.verifies && check.reliable && check.epoch == now
                })
                .map(|(passed, _)| passed.as_str())
                .chain(std::iter::once(signature.as_str()))
                .collect();
            let made_up: Vec<String> = self
                .task
                .checks
                .iter()
                .filter(|(old_sig, check)| {
                    !check.passed
                        && *old_sig != &signature
                        && old_sig.contains(" && ")
                        && !matching_prior.contains(old_sig)
                        && old_sig.split(" && ").all(|part| {
                            passes_now
                                .iter()
                                .any(|passed| same_check_signature(passed, part))
                        })
                })
                .map(|(old_sig, _)| old_sig.clone())
                .collect();
            for old_sig in matching_prior.into_iter().chain(made_up) {
                self.task.checks.remove(&old_sig);
                self.task.failures.remove(&old_sig);
                if self.task.regression.as_deref() == Some(old_sig.as_str()) {
                    self.task.regression = None;
                }
            }
            self.task
                .unconfirmed
                .retain(|unconfirmed| !same_check_signature(&signature, unconfirmed));
        }
        if self.task.checks.len() >= MAX_TRACKED_KEYS
            && !self.task.checks.contains_key(&signature)
            && let Some(oldest) = self
                .task
                .checks
                .iter()
                .min_by_key(|(_, check)| check.order)
                .map(|(name, _)| name.clone())
        {
            self.task.checks.remove(&oldest);
        }
        self.task.checks.insert(
            signature.clone(),
            Check {
                passed: !failed,
                streak,
                epoch,
                order: self.task.check_runs,
                verifies,
                reliable: exit_reliable,
                at_ms: crate::activity::now_ms(),
                not_started: false,
            },
        );
        if failed {
            if self.task.failures.len() >= MAX_TRACKED_KEYS
                && !self.task.failures.contains_key(&signature)
                && let Some(first) = self.task.failures.keys().next().cloned()
            {
                self.task.failures.remove(&first);
            }
            *self.task.failures.entry(signature.clone()).or_default() += 1;
            self.task.last_check_failed = true;
            if self.task.passed.contains(&signature)
                && self.task.regressed.insert(signature.clone())
            {
                if self.task.regressed.len() > MAX_TRACKED_KEYS
                    && let Some(first) = self.task.regressed.first().cloned()
                {
                    self.task.regressed.remove(&first);
                }
                self.task.regression = Some(signature);
            }
        } else {
            self.task.failures.remove(&signature);
            self.task.last_check_failed = false;
            if self.task.regression.as_ref() == Some(&signature) {
                self.task.regression = None;
            }
            // A zero exit from a pipeline is `tail`'s, not the build's:
            // enough to end a streak, not to call it a pass.
            if exit_reliable {
                if self.task.passed.len() >= MAX_TRACKED_KEYS
                    && !self.task.passed.contains(&signature)
                    && let Some(first) = self.task.passed.first().cloned()
                {
                    self.task.passed.remove(&first);
                }
                self.task.passed.insert(signature);
            }
        }
    }

    fn admit_call(&mut self, call: &Call, changes_files: bool) {
        if changes_files {
            self.task.changes += 1;
            self.task.since_consult += 1;
            self.task.since_review += 1;
            self.task.ralph_changes += 1;
            if let Call::Edit { paths } = call {
                for path in paths {
                    if let Some(area) = subsystem_of(path) {
                        self.task.subsystems.insert(area);
                    }
                }
            }
        }
        if matches!(call, Call::RalphDone) {
            self.task.ralph_changes = 0;
            self.task.ralph_scored = false;
            self.task.last_check_failed = false;
        }
    }

    /// Records how an allowed call ended. `output` is what the tool
    /// returned, read only for a piped command's failure markers.
    ///
    /// Returns `true` ONLY when THIS exact tool invocation recorded a fresh,
    /// reliable, verifying passing check at the current workspace epoch (R6-08).
    /// Non-verifying commands (such as `pwd`, `ls`, `cat`), mutating commands,
    /// detached commands, unreliable piped exits, and failed commands ALWAYS return `false`.
    pub fn after_tool(
        &mut self,
        name: &str,
        arguments: &BTreeMap<String, Value>,
        is_error: bool,
        output: &str,
    ) -> bool {
        match self.classify(name, arguments) {
            Call::Edit { .. } if self.planning => {
                if !is_error {
                    self.task.plan_reviewed = false;
                    // A rewritten plan is a different thing to review. It
                    // is not a change to the code, so checks stay current.
                    self.task.plan_edits += 1;
                }
                false
            }
            // Not a change to the code: it was not counted as one, and the
            // checks that ran before it still describe the code.
            Call::Edit { paths } if !paths.iter().any(|path| self.changes_code(path)) => false,
            Call::Edit { .. } if is_error => {
                // The edit did not happen, so it is not counted.
                self.task.changes = self.task.changes.saturating_sub(1);
                self.task.since_consult = self.task.since_consult.saturating_sub(1);
                self.task.since_review = self.task.since_review.saturating_sub(1);
                self.task.ralph_changes = self.task.ralph_changes.saturating_sub(1);
                false
            }
            Call::Edit { .. } => {
                self.task.epoch += 1;
                false
            }
            Call::Shell { shell, .. } => {
                if shell.mutating {
                    // Even a failed one may have changed files part-way.
                    self.task.epoch += 1;
                }
                let Some(signature) = shell.signature else {
                    return false;
                };
                // Put in the background with `&`: the line came back at
                // once, and nothing it returned says how the command ended.
                // It is recorded as started, and as neither a pass nor a
                // failure, unless the shell could not even start it.
                if shell.detached && !is_error {
                    if !self.task.unconfirmed.contains(&signature) {
                        self.task.unconfirmed.push(signature);
                    }
                    return false;
                }
                let failed = is_error || (!shell.exit_reliable && output_reports_failure(output));
                let epoch = self.task.epoch;
                // The same command run to its end supersedes one of it
                // that was left running and never reported.
                self.task
                    .unconfirmed
                    .retain(|unconfirmed| *unconfirmed != signature);
                self.task
                    .pending
                    .retain(|_, pending| pending.signature != signature);
                let verifies = !shell.mutating;
                self.record_check(
                    signature.clone(),
                    failed,
                    shell.exit_reliable,
                    epoch,
                    verifies,
                );
                if failed
                    && program_not_found(output, &signature)
                    && let Some(check) = self.task.checks.get_mut(&signature)
                {
                    check.not_started = true;
                }
                verifies && !failed && shell.exit_reliable
            }
            _ => false,
        }
    }

    fn worst_streak(&self) -> Option<(&str, u32)> {
        self.task
            .failures
            .iter()
            .max_by_key(|(_, count)| **count)
            .map(|(command, count)| (command.as_str(), *count))
    }

    fn final_review_due(&self) -> bool {
        let substantial = self.rules.thresholds.substantial_edits;
        // A review covers the workspace as it was. One changed file later
        // it no longer describes the work.
        ((self.rules.triggers.final_review && self.task.changes >= substantial)
            || self.task.arbitration_review_owed)
            && (!self.task.reviewed || self.task.since_review > 0)
    }

    // -- Freshness ---------------------------------------------------------

    /// The files changed in a way no tool call of this session accounts
    /// for (the user edited one, a script wrote some): earlier checks and
    /// reviews no longer describe the workspace.
    pub fn workspace_changed(&mut self) {
        self.task.epoch += 1;
        self.task.since_review += 1;
    }

    /// Whether the call is a command followed as a check: one whose pass is
    /// evidence about the files as they are when it ends.
    pub fn is_check(&self, name: &str, arguments: &BTreeMap<String, Value>) -> bool {
        matches!(
            self.classify(name, arguments),
            Call::Shell { shell, .. } if shell.signature.is_some() && !shell.mutating
        )
    }

    /// Takes account of files that changed without a call that says so (a
    /// script wrote them, a job left running did, somebody else): checks from
    /// before no longer describe the project. Returns whether any of them is
    /// the project's.
    pub fn files_changed(&mut self, paths: &[String]) -> bool {
        let source = paths.iter().any(|path| self.changes_code(path));
        if source {
            self.workspace_changed();
        }
        source
    }

    /// The workspace epoch: a number that changes whenever the task's files
    /// are known to have changed.
    pub fn epoch(&self) -> u64 {
        self.task.epoch
    }

    /// Why the task's verification is out of date, when it is: checks were
    /// run, and every one of them ran before the latest change to the
    /// files. A final review may not rest on that.
    pub fn stale_verification(&self) -> Option<String> {
        self.evidence_problem().map(|problem| problem.reason)
    }

    /// [`Self::stale_verification`], with which of the two it is: a check
    /// that ran before the files last changed, or one still running.
    pub fn evidence_problem(&self) -> Option<Unready> {
        // A check still running has no result. The primary is told to wait
        // for it once; one whose end is never reported stops standing in
        // the way, and is reported to the advisor as unconfirmed. So does
        // every one, once the primary has been sent back to wait as often
        // as it may be sent back for anything: a primary that starts
        // another check each time is not kept waiting for ever.
        let waited_out = self
            .task
            .reverify
            .as_ref()
            .is_some_and(|reverify| reverify.waits >= MAX_EVIDENCE_RETRIES);
        if !waited_out
            && let Some(pending) = self
                .task
                .pending
                .values()
                .find(|pending| pending.verifies && !pending.asked)
        {
            return Some(Unready {
                reason: format!(
                    "`{}` was started and is still running, so it has no result yet. Wait for it to finish and see how it ended.",
                    pending.signature
                ),
                running: true,
            });
        }
        let latest = self
            .task
            .checks
            .iter()
            .filter(|(_, check)| check.verifies)
            .max_by_key(|(_, check)| check.order)?;
        let (command, check) = latest;
        let behind = self.task.epoch.saturating_sub(check.epoch);
        (behind > 0).then(|| Unready {
            reason: format!(
                "the last check, `{command}`, ran before the {} to the files, so its result ({}) says nothing about the code as it is. Run it again.",
                if behind == 1 {
                    "latest change".to_owned()
                } else {
                    format!("latest {behind} changes")
                },
                match (check.passed, check.reliable) {
                    (true, true) => "pass",
                    (true, false) => "no failure seen",
                    (false, _) => "failure",
                }
            ),
            running: false,
        })
    }

    /// The commands GoshCoder watched in this task, newest first: how each
    /// last ended and whether the files have changed since. This is the
    /// application's record, for the advisor to hold the primary model's
    /// account against.
    pub fn check_report(&self) -> Vec<String> {
        let mut checks = self.task.checks.iter().collect::<Vec<_>>();
        checks.sort_by_key(|(_, check)| std::cmp::Reverse(check.order));
        let mut lines = checks
            .into_iter()
            .take(12)
            .map(|(command, check)| {
                let outcome = match (check.passed, check.streak) {
                    (true, _) if check.reliable => "passed".to_owned(),
                    // Its own exit status was not to be had: what is known
                    // is less than a pass, and is said as what it is.
                    (true, _) => "no failure seen in its output (its own exit status was not reported: it was piped on, or other commands ran after it)".to_owned(),
                    (false, streak) if streak > 1 => {
                        format!("FAILED ({streak} times in a row)")
                    }
                    (false, _) => "FAILED".to_owned(),
                };
                let behind = self.task.epoch.saturating_sub(check.epoch);
                let freshness = if behind == 0 {
                    "current: no file has changed since".to_owned()
                } else {
                    format!(
                        "STALE: {behind} change{} to the files since, so this says nothing about the code as it is",
                        if behind == 1 { "" } else { "s" }
                    )
                };
                let kind = if check.verifies {
                    ""
                } else {
                    " (rewrites files; not a verification)"
                };
                format!("`{command}`{kind}: {outcome} on its last run; {freshness}")
            })
            .collect::<Vec<_>>();
        for pending in self.task.pending.values() {
            lines.push(format!(
                "`{}`: started and still running; it has no result yet",
                pending.signature
            ));
        }
        for signature in &self.task.unconfirmed {
            lines.push(format!(
                "`{signature}`: started and left running; how it ended was never reported, so it is neither a pass nor a failure"
            ));
        }
        let verifying = self.task.checks.values().any(|check| check.verifies);
        if !verifying && self.task.changes > 0 {
            lines.push(format!(
                "No test, build or check command was run in this task, which changed files in {} call{}.",
                self.task.changes,
                if self.task.changes == 1 { "" } else { "s" }
            ));
        } else if self.stale_verification().is_some() {
            lines.push(
                "Nothing has been run since the latest change: no result above describes the code as it is now."
                    .to_owned(),
            );
        }
        lines
    }

    /// The state of the evidence a decision would be judged on: it changes
    /// when the files change, when a command produces a new result, and
    /// when the user says something more.
    pub fn evidence_stamp(&self) -> String {
        // A check still running that the primary has not been told to wait
        // for counts: being told is itself something that happened.
        let waiting = self
            .task
            .pending
            .values()
            .filter(|pending| !pending.asked)
            .count();
        format!(
            "e{}:c{}:r{}:p{}:b{}:u{}",
            self.task.epoch,
            self.task.check_runs,
            self.task.requirements,
            self.task.plan_edits,
            waiting,
            self.task.unconfirmed.len()
        )
    }

    /// A final review was asked for and could not rest on the evidence as
    /// it is (`problem`: a check from before the last change, one still
    /// running), so nothing was sent. Returns whether the primary may be
    /// sent back to put the evidence right.
    ///
    /// Being refused is not being sent back. The primary may ask for the
    /// review itself as often as it likes and be refused each time: that
    /// costs nothing and uses nothing up. What is bounded is how often the
    /// application sends it back ([`Self::sent_back_for_evidence`]), and
    /// being told to wait for a check that is still running is not counted
    /// there either: such a check is waited for once and then stops
    /// standing in the way.
    pub fn evidence_not_ready(&mut self, problem: &Unready) -> bool {
        let (attempts, waits, sent) = self
            .task
            .reverify
            .as_ref()
            .map_or((0, 0, None), |reverify| {
                (reverify.attempts, reverify.waits, reverify.sent.clone())
            });
        // The evidence as it stands, before the checks still running are
        // marked as waited for when the primary is sent back: that marking
        // is what lets the next turn's end ask again even if their end is
        // never reported. A self-initiated refusal does not mark them, so
        // asking again in the same turn cannot bypass the running check.
        let stamp = self.evidence_stamp();
        self.task.reverify = Some(Reverify {
            attempts,
            stamp,
            reason: problem.reason.clone(),
            running: problem.running,
            waits,
            sent,
        });
        if !problem.running && attempts >= MAX_EVIDENCE_RETRIES {
            return false;
        }
        self.task.final_nudged = false;
        self.task.user_nudged = false;
        if let Some(objection) = self.task.objection.as_mut() {
            objection.nudged = false;
        }
        true
    }

    /// The application sent the primary back to put the evidence right,
    /// after a refusal ([`Self::evidence_not_ready`]). This is what is
    /// counted against [`MAX_EVIDENCE_RETRIES`], unless all it was told is
    /// to wait for a check that is still running.
    pub fn sent_back_for_evidence(&mut self) {
        // Sent back on the refusal itself: the state is the one refused,
        // as it was before the checks still running were marked as waited
        // for, so that the next turn's end may ask again once.
        let stamp = self
            .task
            .reverify
            .as_ref()
            .map(|reverify| reverify.stamp.clone());
        if let Some(stamp) = stamp {
            self.count_send_back(stamp);
        }
    }

    fn count_send_back(&mut self, stamp: String) {
        if let Some(reverify) = self.task.reverify.as_mut() {
            if reverify.running {
                reverify.waits += 1;
                for pending in self.task.pending.values_mut() {
                    pending.asked = true;
                }
            } else {
                reverify.attempts += 1;
            }
            reverify.sent = Some(stamp);
        }
    }

    /// How many times the application has sent the primary back for stale
    /// evidence since a review last passed.
    pub fn evidence_retries(&self) -> u32 {
        self.task
            .reverify
            .as_ref()
            .map_or(0, |reverify| reverify.attempts)
    }

    // -- Consultations -----------------------------------------------------

    fn admissible(&self) -> Result<(), LimitHit> {
        if self.task.standoff {
            return Err(LimitHit::Revisions(self.task.rounds));
        }
        if self.task.requests >= self.limits.per_task {
            return Err(LimitHit::PerTask(self.limits.per_task));
        }
        if self.session_requests >= self.limits.per_session {
            return Err(LimitHit::PerSession(self.limits.per_session));
        }
        Ok(())
    }

    /// Counts an advisor request about to be made. The primary model's are
    /// refused past the limits; the user's own (`/advisor consult`) never
    /// are.
    pub fn admit(&mut self, by_user: bool) -> Result<(), LimitHit> {
        if !by_user {
            self.admissible()?;
        }
        self.task.requests += 1;
        self.session_requests += 1;
        Ok(())
    }

    /// Refunds a previously admitted consultation slot when the advisor request
    /// failed before producing a verdict (e.g. network error or timeout), so
    /// transient availability failures do not permanently exhaust consultation budgets.
    pub fn refund_failed_request(&mut self) {
        self.task.requests = self.task.requests.saturating_sub(1);
        self.session_requests = self.session_requests.saturating_sub(1);
    }

    /// Records which advisor model produced the latest verdict so that a
    /// substitute advisor (or an arbitrator acting as substitute advisor) can
    /// never subsequently arbitrate its own disputed `revise` verdict.
    pub fn note_verdict_participant(
        &mut self,
        status: Status,
        target_reference: &str,
        substituted_by_arbitrator: bool,
    ) {
        match status {
            Status::Revise => {
                let norm = target_reference.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    self.task.streak_advisors.insert(norm);
                }
                if substituted_by_arbitrator {
                    self.task.streak_substituted_by_arbitrator = true;
                }
            }
            Status::Proceed => {
                self.task.streak_advisors.clear();
                self.task.streak_substituted_by_arbitrator = false;
            }
            Status::Escalate | Status::Unclear => {}
        }
    }

    /// The consultation that already answered this decision on this
    /// evidence, if one did in this task.
    ///
    /// `decision` identifies what is being decided and `evidence` the state
    /// it is being decided on. The same decision is reconsidered as soon as
    /// the evidence differs: the files changed, a command produced a new
    /// result, the user said something more, or the request itself reports
    /// a new error or attempt.
    pub fn duplicate_of(&self, decision: &str, evidence: &str) -> Option<u64> {
        self.task
            .asked
            .get(decision)
            .filter(|(asked_on, _)| asked_on == evidence)
            .map(|(_, consultation)| *consultation)
    }

    pub fn remember(&mut self, decision: String, evidence: String, consultation: u64) {
        if self.task.asked.len() >= MAX_TRACKED_KEYS
            && !self.task.asked.contains_key(&decision)
            && let Some(oldest) = self
                .task
                .asked
                .iter()
                .min_by_key(|(_, (_, id))| *id)
                .map(|(k, _)| k.clone())
        {
            self.task.asked.remove(&oldest);
        }
        self.task.asked.insert(decision, (evidence, consultation));
    }

    /// Splits recorded checks into fresh confirmed passes vs failed, stale,
    /// pending or unconfirmed checks for independent arbitration briefs.
    pub fn check_split(&self) -> (Vec<String>, Vec<String>) {
        let mut checks = self.task.checks.iter().collect::<Vec<_>>();
        checks.sort_by_key(|(_, check)| std::cmp::Reverse(check.order));
        let mut confirmed = Vec::new();
        let mut failed_or_pending = Vec::new();
        // The newest 16, and every failure however old: what holds the work
        // up is never left out of the report that says why.
        let shown = checks
            .into_iter()
            .enumerate()
            .filter(|(rank, (_, check))| *rank < 16 || (check.verifies && !check.passed))
            .map(|(_, entry)| entry);
        for (command, check) in shown {
            let behind = self.task.epoch.saturating_sub(check.epoch);
            if check.verifies && check.passed && check.reliable && behind == 0 {
                confirmed.push(format!("`{command}`: passed on its last run; current"));
            } else {
                let status = if !check.passed {
                    if check.streak > 1 {
                        format!("FAILED ({} times in a row)", check.streak)
                    } else {
                        "FAILED".to_owned()
                    }
                } else if !check.reliable {
                    "no failure seen (exit status unreliable — piped or chained)".to_owned()
                } else {
                    "passed earlier".to_owned()
                };
                let freshness = if behind == 0 {
                    "current".to_owned()
                } else {
                    format!(
                        "STALE ({behind} file change{} since)",
                        if behind == 1 { "" } else { "s" }
                    )
                };
                failed_or_pending.push(format!("`{command}`: {status}; {freshness}"));
            }
        }
        for pending in self.task.pending.values() {
            failed_or_pending.push(format!(
                "`{}`: started and still running (no result yet)",
                pending.signature
            ));
        }
        for signature in &self.task.unconfirmed {
            failed_or_pending.push(format!(
                "`{signature}`: started and left running (unconfirmed outcome)"
            ));
        }
        (confirmed, failed_or_pending)
    }

    /// Summarizes evidence freshness for an arbitration brief.
    pub fn evidence_freshness_summary(&self) -> String {
        let mut parts = vec![format!(
            "Workspace epoch: {} ({} file-changing call{}, {} observed check run{})",
            self.task.epoch,
            self.task.changes,
            if self.task.changes == 1 { "" } else { "s" },
            self.task.check_runs,
            if self.task.check_runs == 1 { "" } else { "s" },
        )];
        if !self.task.pending.is_empty() {
            let names = self
                .task
                .pending
                .values()
                .map(|p| p.signature.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Background checks still running: {names}"));
        }
        if let Some(problem) = self.stale_verification() {
            parts.push(format!("Verification freshness warning: {problem}"));
        } else if self.task.checks.values().any(|c| c.verifies) {
            parts.push("Latest verifying check ran at the current workspace epoch.".to_owned());
        } else if self.task.changes > 0 {
            parts.push("No verifying test or build command has been observed yet.".to_owned());
        }
        parts.join("\n")
    }

    /// Every reason the checks seen so far do not add up to verified work.
    /// Empty exactly when a check has reliably passed on the files as they
    /// are now and nothing is failing, unfinished or newer and out of date.
    pub fn verification_blockers(&self) -> Vec<VerificationBlocker> {
        let blocker = |kind: BlockerKind, name: &str, check: &Check| VerificationBlocker {
            kind,
            check: name.to_owned(),
            changes_since: self.task.epoch.saturating_sub(check.epoch),
            last_run_at_ms: check.at_ms,
            detail: String::new(),
        };
        let failure = |(name, check): (&String, &Check)| {
            let kind = if check.not_started {
                BlockerKind::NotStarted
            } else if self.task.epoch > check.epoch {
                BlockerKind::FailedEarlier
            } else {
                BlockerKind::Failed
            };
            blocker(kind, name, check)
        };
        let mut blockers: Vec<VerificationBlocker> = self
            .task
            .checks
            .iter()
            .filter(|(_, check)| check.verifies && !check.passed)
            .map(failure)
            .collect();
        if blockers.is_empty() && self.task.last_check_failed {
            // The last command followed was a formatter or a fixer.
            blockers.extend(
                self.task
                    .checks
                    .iter()
                    .filter(|(_, check)| !check.passed)
                    .max_by_key(|(_, check)| check.order)
                    .map(failure),
            );
        }
        blockers.extend(
            self.task
                .pending
                .values()
                .map(|pending| VerificationBlocker {
                    kind: BlockerKind::Pending,
                    check: pending.signature.clone(),
                    ..VerificationBlocker::default()
                }),
        );
        let out_of_date = self
            .evidence_problem()
            .filter(|problem| !problem.running)
            .map(|problem| problem.reason);
        if out_of_date.is_some() || !self.has_fresh_passing_check() {
            blockers.push(VerificationBlocker {
                kind: BlockerKind::NoFreshPass,
                detail: out_of_date.unwrap_or_default(),
                ..VerificationBlocker::default()
            });
        }
        blockers
    }

    /// The checks that reliably passed on the files as they are now.
    pub fn fresh_passes(&self) -> Vec<String> {
        self.task
            .checks
            .iter()
            .filter(|(_, check)| {
                check.verifies && check.passed && check.reliable && self.task.epoch == check.epoch
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Takes over failures a record holds from before this process, so that
    /// restarting is not a way past them. Only into a tracker that has seen
    /// nothing yet: what it has seen itself is newer.
    pub fn carry_failures(&mut self, failures: &[VerificationBlocker]) {
        if self.task.check_runs > 0 {
            return;
        }
        let behind = |failure: &VerificationBlocker| match failure.kind {
            BlockerKind::FailedEarlier => failure.changes_since.max(1),
            _ => failure.changes_since,
        };
        let oldest = failures.iter().map(behind).max().unwrap_or(0);
        self.task.epoch = self.task.epoch.max(oldest);
        for failure in failures.iter().filter(|failure| failure.is_failure()) {
            self.task.check_runs += 1;
            self.task.checks.insert(
                failure.check.clone(),
                Check {
                    passed: false,
                    streak: 1,
                    epoch: self.task.epoch - behind(failure),
                    order: self.task.check_runs,
                    verifies: true,
                    reliable: false,
                    at_ms: failure.last_run_at_ms,
                    not_started: failure.kind == BlockerKind::NotStarted,
                },
            );
        }
    }

    /// Lets go of failures a review has set aside.
    pub fn forget_failures(&mut self, settled: &[SettledFailure]) {
        for settled in settled {
            let newest = self.task.check_runs;
            if let Some(check) = self.task.checks.get(&settled.check)
                && !check.passed
                && check.at_ms == settled.last_run_at_ms
            {
                if check.order == newest {
                    self.task.last_check_failed = false;
                }
                self.task.checks.remove(&settled.check);
                self.task.failures.remove(&settled.check);
            }
        }
    }

    /// Whether any observed verifying check is currently failing.
    pub fn has_failed_checks(&self) -> bool {
        self.task.last_check_failed
            || self
                .task
                .checks
                .values()
                .any(|check| check.verifies && !check.passed)
    }

    /// Whether at least one verifying test or build command has reliably
    /// passed at the current workspace epoch (no file changes since).
    pub fn has_fresh_passing_check(&self) -> bool {
        self.task.checks.values().any(|check| {
            check.verifies
                && check.passed
                && check.reliable
                && self.task.epoch.saturating_sub(check.epoch) == 0
        })
    }

    /// Advances the workspace epoch to invalidate checks if the workspace
    /// implementation mutated during check execution (B03).
    pub fn invalidate_checks_due_to_mutation(&mut self) {
        self.task.epoch = self.task.epoch.saturating_add(1);
    }

    /// Classification of the most recent dispute in this task, if any.
    pub fn last_dispute_kind(&self) -> Option<DisputeKind> {
        self.task.last_dispute_kind
    }

    /// Most recent dispute record for a given `dispute_key`, if any.
    pub fn dispute_record(&self, dispute_key: &str) -> Option<&DisputeRecord> {
        self.task.disputes.get(dispute_key)
    }

    /// What the policy still requires before this task's work can be called
    /// finished, when something is: the advisor is paused, a recommendation
    /// the policy holds work for is unanswered, a final review is due, or a
    /// consultation is waited for.
    pub fn outstanding(&self) -> Option<String> {
        if let Some(reason) = &self.paused {
            return Some(reason.clone());
        }
        if let Some(objection) = self.enforced_objection() {
            return Some(format!(
                "consultation #{} ended in `{}` and has not been answered",
                objection.consultation,
                objection.status.as_str()
            ));
        }
        if self.final_review_due() {
            return Some("a final review is required and has not been made".to_owned());
        }
        self.task
            .waiting
            .iter()
            .next()
            .map(|(gate, reason)| format!("{}: {reason}", gate.title().to_lowercase()))
    }

    /// Clears prior-phase pending gates (`waiting`, `paused`, `final_review_due`,
    /// `user_requested`) when Auto Mode commits a validated lifecycle phase
    /// transition (e.g., Audit Stage 2 -> Hardening or Hardening -> Sustained),
    /// so stale prior-phase gates never block switching to the destination
    /// phase's configured advisor and arbitrator.
    pub fn clear_phase_gates_for_transition(&mut self) {
        self.paused = None;
        self.task.waiting.clear();
        self.task.risks.clear();
        self.task.user_requested = false;
        self.task.user_nudged = false;
        self.task.reviewed = true;
        self.task.since_review = 0;
        self.task.arbitration_review_owed = false;
        self.task.final_nudged = false;
        self.task.blocks_in_a_row = 0;
        self.task.continues = false;
    }

    /// Clears read-only Audit-phase command records (such as sandbox-denied probes during
    /// Audit Stage 1/2) when entering Hardening in the same session, so Hardening starts with
    /// a clean verification slate while still requiring fresh passing verification inside
    /// Hardening before feature freeze can lift (2.4.3).
    pub fn reset_checks_for_hardening_entry(&mut self) {
        self.task.checks.clear();
        self.task.failures.clear();
        self.task.passed.clear();
        self.task.regressed.clear();
        self.task.regression = None;
        self.task.last_check_failed = false;
    }

    /// Whether a consultation is currently required, so that failing to get
    /// one must stop the run rather than be shrugged off.
    pub fn mandatory(&self) -> bool {
        !self.task.waiting.is_empty() || self.enforced_objection().is_some()
    }

    /// Whether a consultation for `category` is mandatory right now, including
    /// when a proactive `final_verification` call satisfies an owed final review.
    pub fn is_mandatory_for_category(&self, category: Category) -> bool {
        self.mandatory() || (category == Category::FinalVerification && self.final_review_due())
    }

    /// The open objection, when the policy holds work until it is answered.
    fn enforced_objection(&self) -> Option<&Objection> {
        self.task
            .objection
            .as_ref()
            .filter(|_| self.rules.triggers.response)
    }

    /// The recorded reasons a consultation is required, for the advisor.
    pub fn required_by(&self) -> Vec<String> {
        let mut reasons = self
            .task
            .waiting
            .iter()
            .map(|(gate, reason)| format!("{}: {reason}", gate.title()))
            .collect::<Vec<_>>();
        if let Some(objection) = self.enforced_objection() {
            // Says that advice is unanswered, not what it was: this is shown
            // to the advisor before it sees anyone's proposal.
            reasons.push(format!(
                "{}: an earlier consultation in this task ended in `{}` and that has not been settled, so file changes are held",
                Gate::Objection.title(),
                objection.status.as_str()
            ));
        }
        reasons
    }

    /// The advisor answered. Clears the gates a consultation satisfies,
    /// and opens an objection when the answer was not `proceed`.
    pub fn consulted(&mut self, verdict: &Verdict) -> Resolution {
        self.consulted_with_actionable(verdict, &verdict.summary)
    }

    /// Variant of [`Self::consulted`] that compares full actionable objections
    /// (Sections 2–6) rather than only the 240-byte opening sentence, ensuring
    /// repeated late-body objections are accurately detected and bounded.
    pub fn consulted_with_actionable(
        &mut self,
        verdict: &Verdict,
        actionable_fingerprint: &str,
    ) -> Resolution {
        let category = verdict.category;
        let status = verdict.status;
        let objects = matches!(status, Status::Revise | Status::Escalate);
        let was_waiting = self.task.waiting.keys().copied().collect::<Vec<_>>();
        self.task.consultations += 1;
        self.task.blocks_in_a_row = 0;
        self.task.since_consult = 0;
        self.task.planning_done = true;
        self.task.failures.clear();
        self.task.regression = None;
        self.task.ralph_stalled = 0;
        self.task.last_status = Some(status);
        self.task.status_reported = false;
        self.paused = None;
        if self.planning {
            self.task.plan_reviewed = true;
        }
        if self.task.waiting.contains_key(&Gate::MultiSubsystem) {
            self.task.spread_done = true;
        }
        let review = matches!(category, Category::FinalVerification | Category::CodeReview);
        if review {
            // A review that asked for changes has not passed: once they are
            // made, the work is reviewed again.
            self.task.reviewed = !objects;
            if !objects {
                self.task.arbitration_review_owed = false;
            }
            self.task.since_review = 0;
            self.task.reviewed_by = Some(verdict.consultation);
            self.task.final_nudged = false;
            // The review was made: whatever stood in its way no longer does.
            self.task.reverify = None;
        }
        let approved = !self.rules.require_approval || status == Status::Proceed;
        if approved {
            for (signature, pending) in std::mem::take(&mut self.task.risks) {
                if self.task.risks_cleared.len() >= MAX_TRACKED_KEYS
                    && !self.task.risks_cleared.contains(&signature)
                    && let Some(first) = self.task.risks_cleared.first().cloned()
                {
                    self.task.risks_cleared.remove(&first);
                }
                self.task.risks_cleared.insert(signature);
                self.task.risk_allowance.insert(pending.risk.kind);
            }
        } else {
            for pending in self.task.risks.values_mut() {
                pending.verdict = Some(status);
            }
        }

        let mut resolution = Resolution::default();
        for gate in was_waiting {
            let reason = match gate {
                Gate::HighRisk if !approved => Some(format!(
                    "approval is required for high-risk operations and the recommendation was `{}`",
                    status.as_str()
                )),
                Gate::FinalReview if !review => Some(
                    "a final review is a consultation of category `final_verification` or `code_review`"
                        .to_owned(),
                ),
                Gate::FinalReview if objects => Some(format!(
                    "the review's recommendation was `{}`: once that is dealt with, the work is reviewed again",
                    status.as_str()
                )),
                _ => None,
            };
            match reason {
                Some(reason) => resolution.remaining.push((gate, reason)),
                None => {
                    self.task.waiting.remove(&gate);
                    resolution.cleared.push(gate);
                }
            }
        }

        // The user's own consultation is theirs to act on; the exchange
        // that has to be answered, and that is bounded, is the primary
        // model's.
        if !verdict.by_user {
            let compare_text = if actionable_fingerprint.trim().is_empty() {
                verdict.summary.as_str()
            } else {
                actionable_fingerprint.trim()
            };
            match status {
                Status::Revise => {
                    self.task.revise_total += 1;
                    let workspace_progressed = self
                        .task
                        .last_revise_epoch
                        .is_some_and(|prev| self.task.epoch > prev);
                    let checks_unchanged = self
                        .task
                        .last_revise_checks
                        .is_some_and(|prev| self.task.check_runs == prev);
                    let rejected = matches!(
                        self.task.last_response_stance,
                        Some(Stance::Reject | Stance::AdoptPartly)
                    );
                    let new_defect = self
                        .task
                        .last_revise_summary
                        .as_deref()
                        .is_some_and(|prev| {
                            !compare_text.is_empty()
                                && !prev.trim().is_empty()
                                && token_similarity(prev, compare_text) < 0.45
                        });
                    if workspace_progressed && new_defect && !rejected {
                        // Productive corrective work: the executor edited the
                        // workspace without rejecting advice and the advisor
                        // identified a materially distinct new defect. Reset
                        // consecutive disagreement rounds to 1 while keeping
                        // `revise_total` as a strict monotonic ceiling.
                        self.task.rounds = 1;
                    } else {
                        self.task.rounds += 1;
                    }
                    let dispute_kind = if rejected {
                        DisputeKind::ExplicitRejection
                    } else if !workspace_progressed && checks_unchanged {
                        DisputeKind::StalledRevisions
                    } else if !new_defect && self.task.last_revise_summary.is_some() {
                        DisputeKind::RepeatedObjection
                    } else {
                        DisputeKind::TechnicalDeadlock
                    };
                    self.task.last_dispute_kind = Some(dispute_kind);
                    self.task.last_revise_epoch = Some(self.task.epoch);
                    self.task.last_revise_checks = Some(self.task.check_runs);
                    self.task.last_revise_summary = Some(compare_text.to_owned());
                    self.task.last_response_stance = None;
                }
                Status::Proceed => {
                    self.task.rounds = 0;
                    self.task.revise_total = 0;
                    self.task.standoff = false;
                    self.task.last_revise_epoch = None;
                    self.task.last_revise_checks = None;
                    self.task.last_revise_summary = None;
                    self.task.last_response_stance = None;
                    self.task.last_dispute_kind = None;
                }
                Status::Escalate | Status::Unclear => {}
            }
            // A question the advisor put to the user stays with the user:
            // no later answer to the primary model takes it back.
            let escalated = self
                .task
                .objection
                .clone()
                .filter(|open| open.status == Status::Escalate);
            if let Some(open) = escalated.filter(|_| status != Status::Escalate) {
                resolution.objection = Some(open);
            } else if objects {
                let checkpoint =
                    status == Status::Revise && (category == Category::Planning || self.planning);
                let objection =
                    Objection::new(verdict.consultation, status, &verdict.summary, checkpoint);
                self.task.objection = Some(objection.clone());
                resolution.objection = Some(objection);
            } else if status == Status::Proceed {
                self.task.objection = None;
            }
            let max_total_revises = self.limits.revision_rounds.saturating_mul(2).max(4);
            let ceiling_hit = self.task.revise_total >= max_total_revises;
            if status == Status::Revise
                && (self.task.rounds >= self.limits.revision_rounds || ceiling_hit)
            {
                // Neither model gets the last word, and no further request
                // is spent on the argument: either an eligible technical
                // deadlock goes to the configured arbitrator, or the user
                // decides.
                let reported_rounds = if self.task.rounds >= self.limits.revision_rounds {
                    self.task.rounds
                } else {
                    self.task.revise_total
                };
                self.task.standoff = true;
                self.paused = Some(standoff_reason(reported_rounds));
                self.pause_owner = PauseOwner::Other;
                resolution.standoff = Some(reported_rounds);
                resolution.dispute_kind = self
                    .task
                    .last_dispute_kind
                    .or(Some(DisputeKind::TechnicalDeadlock));
            }
        }
        resolution
    }

    /// Classifies the current review-cycle state across the 8 Section 13 causes
    /// so orchestration can distinguish legitimate progress from repeated
    /// objections, missing evidence, provider errors, or genuine technical deadlocks.
    pub fn classify_review_progress(&self) -> ReviewProgressClassification {
        if !self.task.pending.is_empty() || self.stale_verification().is_some() {
            return ReviewProgressClassification::MissingEvidence;
        }
        match self.task.last_dispute_kind {
            Some(DisputeKind::ExplicitRejection | DisputeKind::TechnicalDeadlock) => {
                ReviewProgressClassification::GenuineTechnicalDisagreement
            }
            Some(DisputeKind::RepeatedObjection) => {
                let progressed = self
                    .task
                    .last_revise_epoch
                    .is_some_and(|prev| self.task.epoch > prev);
                if progressed {
                    ReviewProgressClassification::AlreadyAddressedRepeatedObjections
                } else {
                    ReviewProgressClassification::UnaddressedRepeatedObjections
                }
            }
            Some(DisputeKind::StalledRevisions) => {
                ReviewProgressClassification::UnaddressedRepeatedObjections
            }
            None => ReviewProgressClassification::SubstantiveProgressWithNewEvidence,
        }
    }

    /// Evaluates whether the current standoff is eligible for independent
    /// technical arbitration, enforcing all safety boundaries, budget caps,
    /// background-check waits and duplicate-dispute deduplication.
    pub fn evaluate_arbitration(
        &self,
        enabled: bool,
        dispute_key: &str,
    ) -> Result<DisputeKind, NonArbitrableReason> {
        self.evaluate_arbitration_for_target(enabled, dispute_key, "")
    }

    /// Variant of [`Self::evaluate_arbitration`] that also verifies the
    /// configured `arbitrator_ref` did not act as a substitute advisor for the
    /// disputed verdict currently in standoff (Section 10 self-arbitration ban).
    pub fn evaluate_arbitration_for_target(
        &self,
        enabled: bool,
        dispute_key: &str,
        arbitrator_ref: &str,
    ) -> Result<DisputeKind, NonArbitrableReason> {
        if !enabled {
            return Err(NonArbitrableReason::Disabled);
        }
        let norm_arb = arbitrator_ref.trim().to_ascii_lowercase();
        if self.task.streak_substituted_by_arbitrator
            || (!norm_arb.is_empty() && self.task.streak_advisors.contains(&norm_arb))
        {
            let label = if arbitrator_ref.trim().is_empty() {
                "configured arbitrator".to_owned()
            } else {
                arbitrator_ref.trim().to_owned()
            };
            return Err(NonArbitrableReason::SubstituteAdvisorConflict(label));
        }
        if let Some(pending) = self.task.pending.values().next() {
            return Err(NonArbitrableReason::BackgroundPending(
                pending.signature.clone(),
            ));
        }
        if self
            .task
            .objection
            .as_ref()
            .is_some_and(|open| open.status == Status::Escalate)
        {
            return Err(NonArbitrableReason::EscalatedToUser);
        }
        if self.rules.require_approval && !self.task.risks.is_empty() {
            return Err(NonArbitrableReason::HighRiskApprovalRequired);
        }
        let stamp = self.evidence_stamp();
        if let Some(existing) = self.task.disputes.get(dispute_key)
            && existing.evidence_stamp == stamp
        {
            return Err(NonArbitrableReason::DuplicateDispute(existing.arbitration));
        }
        if self.task.arbitrations >= self.arbitration_limits.per_task {
            return Err(NonArbitrableReason::BudgetPerTask(
                self.arbitration_limits.per_task,
            ));
        }
        if self.session_arbitrations >= self.arbitration_limits.per_session {
            return Err(NonArbitrableReason::BudgetPerSession(
                self.arbitration_limits.per_session,
            ));
        }
        Ok(self
            .task
            .last_dispute_kind
            .unwrap_or(DisputeKind::TechnicalDeadlock))
    }

    /// Applies an arbitration verdict to the advisory state machine while
    /// enforcing every safety boundary:
    /// - Malformed/invalid verdicts, `escalate_to_user`, `needs_human_authorization`,
    ///   or `!may_continue` ALWAYS pause for the user.
    /// - High-risk approvals and advisor `Status::Escalate` are NEVER waived.
    /// - Failed or stale tests are NEVER converted into passed/verified work.
    pub fn apply_arbitration(
        &mut self,
        arbitration: u64,
        dispute_key: String,
        verdict: &ArbitrationVerdict,
    ) -> ArbitrationEffect {
        self.task.arbitrations += 1;
        self.session_arbitrations += 1;
        let stamp = self.evidence_stamp();
        if self.task.disputes.len() >= MAX_TRACKED_KEYS
            && !self.task.disputes.contains_key(&dispute_key)
            && let Some(oldest) = self
                .task
                .disputes
                .iter()
                .min_by_key(|(_, record)| record.arbitration)
                .map(|(k, _)| k.clone())
        {
            self.task.disputes.remove(&oldest);
        }
        self.task.disputes.insert(
            dispute_key.clone(),
            DisputeRecord {
                arbitration,
                dispute_key,
                evidence_stamp: stamp,
                outcome: verdict.outcome,
                summary: verdict.summary.clone(),
                corrective_actions: verdict.corrective_actions.clone(),
                required_verification: verdict.required_verification.clone(),
            },
        );

        // Hard fail-closed safety invariants: never waive human authorization,
        // high-risk approval, advisor escalation, or invalid/contradictory verdicts.
        if !verdict.valid {
            let reason = format!(
                "Arbitration #{arbitration} returned an invalid response ({}); pausing for your decision.",
                verdict
                    .validation_error
                    .as_deref()
                    .unwrap_or("unstructured output")
            );
            self.task.standoff = true;
            self.paused = Some(reason.clone());
            return ArbitrationEffect::PauseForUser { reason };
        }
        if self.rules.require_approval && !self.task.risks.is_empty() {
            let reason = format!(
                "Arbitration #{arbitration} cannot waive explicit approval for a high-risk operation; pausing for your decision."
            );
            self.task.standoff = true;
            self.paused = Some(reason.clone());
            return ArbitrationEffect::PauseForUser { reason };
        }
        if self
            .task
            .objection
            .as_ref()
            .is_some_and(|open| open.status == Status::Escalate)
        {
            let reason = format!(
                "Arbitration #{arbitration} cannot override an advisor escalation to the user; pausing for your decision."
            );
            self.task.standoff = true;
            self.paused = Some(reason.clone());
            return ArbitrationEffect::PauseForUser { reason };
        }
        if verdict.outcome == ArbitrationOutcome::EscalateToUser
            || verdict.needs_human_authorization
            || !verdict.may_continue
        {
            let reason = format!(
                "Arbitration #{arbitration} ({}) requires your decision: {}",
                verdict.outcome.as_str(),
                clip(&verdict.summary, 280)
            );
            self.task.standoff = true;
            self.paused = Some(reason.clone());
            return ArbitrationEffect::PauseForUser { reason };
        }

        // Routine technical dispute resolved within authorized scope: lift the
        // standoff pause so the executor can continue, while strictly preserving
        // verification, review invariants, and the cumulative `revise_total` cap.
        let has_failed_checks = self.has_failed_checks();
        let has_stale_checks = self.stale_verification().is_some();
        let has_unverified_changes = self.rules.triggers.final_review
            && self.task.changes > 0
            && self.task.checks.is_empty();
        let verification_pending = has_failed_checks
            || has_stale_checks
            || has_unverified_changes
            || !verdict.required_verification.is_empty();

        self.task.standoff = false;
        self.paused = None;
        self.pause_owner = PauseOwner::None;
        self.task.rounds = 0;
        // Preserve `self.task.revise_total` monotonically so arbitration cannot
        // create unbounded multi-cycle review loops across one task.
        self.task.streak_advisors.clear();
        self.task.streak_substituted_by_arbitrator = false;
        self.task.blocks_in_a_row = 0;
        self.task.last_revise_epoch = None;
        self.task.last_revise_checks = None;
        self.task.last_revise_summary = None;
        self.task.last_response_stance = None;
        self.task.objection = None;

        match verdict.outcome {
            ArbitrationOutcome::UpholdExecutor => {
                if verification_pending {
                    // An arbitrator can NEVER turn a failed or stale check into
                    // a passed check or waive required verification.
                    self.task.reviewed = false;
                    self.task.arbitration_review_owed = true;
                    self.task.final_nudged = false;
                    self.task.waiting.insert(
                        Gate::FinalReview,
                        format!(
                            "arbitration #{arbitration} preserved mandatory verification before completion"
                        ),
                    );
                    let mut reqs = verdict.required_verification.clone();
                    if has_failed_checks {
                        reqs.push(
                            "Re-run and fix failing checks (arbitration cannot waive failed tests)."
                                .to_owned(),
                        );
                    }
                    if let Some(stale) = self.stale_verification() {
                        reqs.push(format!("Bring stale verification current: {stale}"));
                    }
                    if has_unverified_changes {
                        reqs.push(
                            "Run verification checks on modified files (arbitration cannot declare unverified changes verified)."
                                .to_owned(),
                        );
                    }
                    ArbitrationEffect::ContinueWork {
                        summary: verdict.summary.clone(),
                        corrective_actions: verdict.corrective_actions.clone(),
                        required_verification: reqs,
                        requires_fresh_review: true,
                    }
                } else {
                    self.task.reviewed = true;
                    self.task.arbitration_review_owed = false;
                    self.task.since_review = 0;
                    self.task.waiting.remove(&Gate::FinalReview);
                    ArbitrationEffect::ResolvedProceed {
                        summary: verdict.summary.clone(),
                        required_verification: Vec::new(),
                    }
                }
            }
            ArbitrationOutcome::UpholdAdvisor
            | ArbitrationOutcome::RequireCorrectiveWork
            | ArbitrationOutcome::RecommendAlternative
            | ArbitrationOutcome::RequireAdditionalEvidence => {
                // Keep final review pending so fresh evidence and review must
                // still succeed after corrective changes / additional tests.
                self.task.reviewed = false;
                self.task.arbitration_review_owed = true;
                self.task.final_nudged = false;
                self.task.waiting.insert(
                    Gate::FinalReview,
                    format!(
                        "arbitration #{arbitration} requires corrective work and/or fresh verification before completion"
                    ),
                );
                ArbitrationEffect::ContinueWork {
                    summary: verdict.summary.clone(),
                    corrective_actions: verdict.corrective_actions.clone(),
                    required_verification: verdict.required_verification.clone(),
                    requires_fresh_review: true,
                }
            }
            ArbitrationOutcome::EscalateToUser => unreachable!("handled above"),
        }
    }

    /// The primary model's recorded answer to an objection: what it is
    /// doing with the recommendation, and why.
    ///
    /// Adopting settles it, except at the planning checkpoint, where the
    /// corrected plan goes back to the advisor. Setting it aside settles it
    /// when a justification is given; whether the justification is a good
    /// one is not something this can judge, which is why the user is shown
    /// every answer. An `escalate` is the user's to settle, and approval of
    /// a high-risk operation, where that is required, is not obtained this
    /// way.
    pub fn respond(&mut self, stance: Stance, explanation: &str) -> Result<Answered, String> {
        let Some(objection) = self.task.objection.clone() else {
            return Err(format!(
                "There is no open recommendation to respond to. {RESPONSE_TOOL_NAME} answers a consultation that ended in `revise`."
            ));
        };
        if objection.status == Status::Escalate {
            return Err(format!(
                "Consultation #{} ended in `escalate`: that is for the user to settle, not for you. Stop and put the open question to them.",
                objection.consultation
            ));
        }
        let words = explanation.split_whitespace().count();
        if stance.sets_aside() && words < MIN_JUSTIFICATION_WORDS {
            return Err(format!(
                "Setting the advisor's recommendation aside needs a justification, and \"{}\" is not one. Say concretely why it is wrong or unnecessary here: the user requirement, the verified evidence or the constraint that contradicts it.",
                clip(explanation.trim(), 120)
            ));
        }
        if !stance.sets_aside() && words < MIN_ADOPTION_WORDS {
            return Err(
                "Say what you are changing to adopt the recommendation, in a sentence.".to_owned(),
            );
        }
        self.task.blocks_in_a_row = 0;
        self.task.last_response_stance = Some(stance);
        if stance == Stance::Adopt && objection.checkpoint {
            if let Some(open) = self.task.objection.as_mut() {
                open.adopted = true;
            }
            return Ok(Answered {
                consultation: objection.consultation,
                status: objection.status,
                settled: false,
            });
        }
        self.task.objection = None;
        if stance == Stance::Adopt && !self.task.standoff {
            // Agreement, not another round of an argument.
            self.task.rounds = 0;
            self.task.revise_total = 0;
        }
        if stance == Stance::Reject && self.task.reviewed_by == Some(objection.consultation) {
            // The review happened and the disagreement is on the record:
            // the review requirement is met until the files change again.
            self.task.reviewed = true;
            self.task.since_review = 0;
            self.task.waiting.remove(&Gate::FinalReview);
        }
        Ok(Answered {
            consultation: objection.consultation,
            status: objection.status,
            settled: true,
        })
    }

    /// Puts back an objection that was open when the session was last
    /// closed.
    pub fn restore_objection(&mut self, objection: Objection) {
        self.task.objection = Some(objection);
        self.task.continues = true;
    }

    /// Restores durable consultation budgets, arbitration budgets, rounds,
    /// unresolved standoff/pause state, open objection and dispute history
    /// when reopening a saved session.
    pub fn restore_state(&mut self, state: RestoredState) {
        self.session_requests = state.session_requests;
        self.session_arbitrations = state.session_arbitrations;
        self.overrides = state.overrides;
        self.task.requests = state.task_requests;
        self.task.consultations = state.consultations;
        self.task.rounds = state.rounds;
        self.task.revise_total = state.revise_total;
        self.task.standoff = state.standoff;
        self.task.arbitrations = state.task_arbitrations;
        self.task.objection = state.objection;
        self.paused = state.paused;
        self.pause_owner = if self.paused.is_some() {
            PauseOwner::Other
        } else {
            PauseOwner::None
        };
        self.task.disputes.clear();
        for record in state.disputes.into_iter().take(MAX_TRACKED_KEYS) {
            self.task
                .disputes
                .insert(record.dispute_key.clone(), record);
        }
        self.task.streak_advisors = state.streak_advisors;
        self.task.streak_substituted_by_arbitrator = state.streak_substituted_by_arbitrator;
        if self.task.standoff || self.paused.is_some() || self.task.objection.is_some() {
            self.task.continues = true;
        }
    }

    /// Stops gated work until the user decides (non-provider gate/escalation pause).
    pub fn pause(&mut self, reason: impl Into<String>) {
        self.paused = Some(reason.into());
        self.pause_owner = PauseOwner::Other;
    }

    /// Stops gated work specifically because the advisor or arbitrator provider was
    /// unavailable/unreachable so validated failover can safely lift ONLY provider pauses (B09).
    pub fn pause_for_provider(&mut self, reason: impl Into<String>) {
        self.paused = Some(reason.into());
        self.pause_owner = PauseOwner::ProviderOutage;
    }

    /// Stops gated work specifically because consultation `consultation_id` escalated a
    /// pure scope-authorization question (R6-02).
    pub fn pause_for_scope_escalation(&mut self, consultation_id: u64, reason: impl Into<String>) {
        self.paused = Some(reason.into());
        self.pause_owner = PauseOwner::ScopeEscalation(consultation_id);
    }

    pub fn paused(&self) -> Option<&str> {
        self.paused.as_deref()
    }

    /// Returns the consultation ID of an open `Status::Escalate` objection when no
    /// technical standoff or unrelated non-scope pause owns the tracker (R6-02).
    pub fn open_escalate_consultation_id(&self) -> Option<u64> {
        if self.task.standoff {
            return None;
        }
        let cid = self
            .task
            .objection
            .as_ref()
            .filter(|o| o.status == Status::Escalate)
            .map(|o| o.consultation)?;
        if self.paused.is_some() && self.pause_owner != PauseOwner::ScopeEscalation(cid) {
            return None;
        }
        Some(cid)
    }

    /// Lifts ONLY a provider-outage pause during validated failover while preserving
    /// any active engineering standoff, objection, user escalation, or non-provider pause (B09).
    pub fn clear_provider_pause(&mut self) {
        if self.pause_owner == PauseOwner::ProviderOutage {
            self.paused = None;
            self.pause_owner = PauseOwner::None;
        }
    }

    /// Lifts ONLY a pure scope-authorization `Escalate` objection/pause matching
    /// `expected_consultation_id` (NEVER lifting standoffs, `Revise` objections,
    /// provider outages, generic manual pauses, or any other waiting gate; Section 6, R6-02).
    pub fn clear_scope_escalation_pause(&mut self, expected_consultation_id: u64) -> bool {
        if self.task.standoff {
            return false;
        }
        if self.paused.is_some()
            && self.pause_owner != PauseOwner::ScopeEscalation(expected_consultation_id)
        {
            return false;
        }
        let matches_obj = self.task.objection.as_ref().is_some_and(|o| {
            o.consultation == expected_consultation_id && o.status == Status::Escalate
        });
        if !matches_obj {
            return false;
        }
        self.task.objection = None;
        self.task.waiting.remove(&Gate::Objection);
        if self.pause_owner == PauseOwner::ScopeEscalation(expected_consultation_id) {
            self.paused = None;
            self.pause_owner = PauseOwner::None;
        }
        true
    }

    /// Lifts a pause without settling its gates: the user chose to retry.
    pub fn resume(&mut self) {
        self.paused = None;
        self.pause_owner = PauseOwner::None;
        self.task.blocks_in_a_row = 0;
        if self.task.standoff {
            // The user allowed the exchange to go on: another full set of
            // rounds, and no more.
            self.task.standoff = false;
            self.task.rounds = 0;
            self.task.revise_total = 0;
            self.task.last_revise_epoch = None;
            self.task.last_revise_checks = None;
            self.task.last_revise_summary = None;
            self.task.last_response_stance = None;
        }
    }

    /// The user allows what is waiting to go ahead without advice. Returns
    /// the gates that were waived; empty when nothing was waiting.
    pub fn grant_override(&mut self) -> Vec<Gate> {
        let mut waived = self.task.waiting.keys().copied().collect::<Vec<_>>();
        if self.task.objection.is_some() {
            waived.push(Gate::Objection);
        }
        if waived.is_empty() && self.paused.is_none() {
            return waived;
        }
        self.paused = None;
        self.task.objection = None;
        self.task.standoff = false;
        self.task.rounds = 0;
        self.task.revise_total = 0;
        self.task.last_revise_epoch = None;
        self.task.last_revise_checks = None;
        self.task.last_revise_summary = None;
        self.task.last_response_stance = None;
        self.overrides += 1;
        self.task.blocks_in_a_row = 0;
        self.task.since_consult = 0;
        self.task.planning_done = true;
        self.task.spread_done = true;
        self.task.failures.clear();
        self.task.regression = None;
        self.task.ralph_stalled = 0;
        self.task.plan_reviewed = true;
        self.task.reviewed = true;
        self.task.arbitration_review_owed = false;
        self.task.since_review = 0;
        self.task.final_nudged = true;
        self.task.user_nudged = true;
        for (signature, pending) in std::mem::take(&mut self.task.risks) {
            self.task.risks_cleared.insert(signature);
            self.task.risk_allowance.insert(pending.risk.kind);
        }
        self.task.waiting.clear();
        waived
    }

    pub fn snapshot(&self) -> Snapshot {
        let failure_streak = self.worst_streak().map_or(0, |(_, count)| count);
        let waiting = self
            .task
            .waiting
            .iter()
            .map(|(gate, reason)| (*gate, reason.clone()))
            .collect::<Vec<_>>();
        let phase = if self.paused.is_some() {
            Phase::Paused
        } else if !waiting.is_empty() || self.task.objection.is_some() {
            Phase::AwaitingAdvice
        } else if !self.running {
            Phase::Idle
        } else if self.planning || self.task.changes == 0 {
            Phase::Planning
        } else if failure_streak > 0 || self.task.regression.is_some() {
            Phase::Debugging
        } else if self.task.reviewed && self.task.since_review == 0 {
            Phase::Reviewed
        } else {
            Phase::Implementing
        };
        Snapshot {
            task: self.task.number,
            phase,
            changes: self.task.changes,
            consultations: self.task.consultations,
            task_requests: self.task.requests,
            session_requests: self.session_requests,
            limits: self.limits,
            failure_streak,
            waiting,
            paused: self.paused.clone(),
            final_review_due: self.final_review_due(),
            last_status: self.task.last_status,
            overrides: self.overrides,
            objection: self.task.objection.clone(),
            rounds: self.task.rounds,
            standoff: self.task.standoff,
            review: self.task.reviewed_by.map(|consultation| Review {
                consultation,
                passed: self.task.reviewed,
                current: self.task.since_review == 0,
            }),
            checks_stale: self.stale_verification().is_some(),
            arbitrations_task: self.task.arbitrations,
            arbitrations_session: self.session_arbitrations,
            arbitration_limits: self.arbitration_limits,
            last_dispute: self.task.last_dispute_kind,
        }
    }
}

/// Token Jaccard similarity over significant words, used to distinguish an
/// advisor raising a materially new defect from repeating the same objection.
fn token_similarity(left: &str, right: &str) -> f64 {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "before", "after", "must",
        "should", "needs", "need", "still", "when", "then", "than", "have", "has", "not", "are",
        "was", "were", "add", "fix", "use", "check", "update", "code", "file",
    ];
    let tokenize = |text: &str| -> BTreeSet<String> {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(|word| word.to_ascii_lowercase())
            .filter(|word| word.len() >= 3 && !STOP.contains(&word.as_str()))
            .collect()
    };
    let a = tokenize(left);
    let b = tokenize(right);
    if a.is_empty() || b.is_empty() {
        return if left.trim().eq_ignore_ascii_case(right.trim()) {
            1.0
        } else {
            0.0
        };
    }
    let inter = a.intersection(&b).count() as f64;
    let union = a.union(&b).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

fn enabled(rules: &Rules, gate: Gate) -> bool {
    let triggers = rules.triggers;
    match gate {
        Gate::Objection => triggers.response,
        Gate::HighRisk => triggers.high_risk,
        Gate::Debugging => triggers.debugging,
        Gate::Regression => triggers.regression,
        Gate::Planning => triggers.planning,
        Gate::MultiSubsystem => triggers.multi_subsystem,
        Gate::StageCheckpoint => triggers.stage_checkpoint,
        Gate::PlanReview => triggers.plan_review,
        Gate::RalphCheckpoint => triggers.ralph_checkpoint,
        Gate::FinalReview => triggers.final_review,
        Gate::UserRequest => true,
    }
}

fn standoff_reason(rounds: u32) -> String {
    format!(
        "The advisor answered `revise` {rounds} times in a row and the two models have not agreed. Nothing more is sent to the advisor, and gated work is held, until you decide."
    )
}

fn objection_message(name: &str, objection: &Objection) -> String {
    let head = format!(
        "{GATE_PREFIX}: `{name}` was not run. Consultation #{} ended in `{}`: {}",
        objection.consultation,
        objection.status.as_str(),
        clip(&objection.summary, 300)
    );
    match (objection.status, objection.checkpoint, objection.adopted) {
        (Status::Escalate, _, _) => format!(
            "{head}\nThe advisor recommends that the user decide this. Stop here and put the open question to the user; their reply settles it. Do not continue this line of work, and do not reach for the same effect another way."
        ),
        (_, true, true) => format!(
            "{head}\nYou recorded that you adopt the recommendation. This was the planning checkpoint, so the corrected plan goes back to the advisor: call {TOOL_NAME} with the corrected plan. Work continues once it answers `proceed`."
        ),
        (_, true, false) => format!(
            "{head}\nThis was the planning checkpoint. Correct the plan and call {TOOL_NAME} again with the corrected version. If you have good reason not to follow the recommendation, record it instead with {RESPONSE_TOOL_NAME} (decision `reject` or `adopt_partly`) and your justification: the user requirement, verified evidence or constraint that contradicts the advice. The user sees what you record."
        ),
        _ => format!(
            "{head}\nBefore anything else changes, answer it. Either call {TOOL_NAME} again with a corrected approach, or record what you are doing with {RESPONSE_TOOL_NAME}: `adopt` and what you are changing, or `reject` (or `adopt_partly`) with your justification: the user requirement, verified evidence or constraint that contradicts the advice. The user sees what you record."
        ),
    }
}

fn pause_message(reason: &str) -> String {
    format!(
        "{GATE_PREFIX}: paused. {reason} Nothing the policy gates will run until the user decides: they can retry the consultation, allow this once with /advisor override, or turn the advisor off. Stop here and tell the user exactly that."
    )
}

fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::advisor::{Thresholds, Triggers};

    /// A consultation by the primary model, numbered as the session would.
    trait Answered {
        fn answered(&mut self, category: Category, status: Status) -> Resolution;
    }

    impl Answered for Tracker {
        fn answered(&mut self, category: Category, status: Status) -> Resolution {
            let consultation = u64::from(self.snapshot().consultations) + 1;
            self.consulted(&Verdict {
                consultation,
                category,
                status,
                summary: "The plan skips input validation.".to_owned(),
                by_user: false,
            })
        }
    }

    fn rules(triggers: Triggers, thresholds: Thresholds) -> Rules {
        Rules {
            triggers,
            thresholds,
            require_approval: false,
            protected_paths: Vec::new(),
        }
    }

    fn balanced() -> Tracker {
        let mut tracker = Tracker::new(
            rules(Triggers::BALANCED, Thresholds::BALANCED),
            Limits::default(),
        );
        tracker.begin_run("add the feature");
        tracker
    }

    fn only(triggers: Triggers) -> Tracker {
        let mut tracker = Tracker::new(rules(triggers, Thresholds::BALANCED), Limits::default());
        tracker.begin_run("do the thing");
        tracker
    }

    fn args(key: &str, value: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([(key.to_owned(), json!(value))])
    }

    fn edit(tracker: &mut Tracker, path: &str) -> Decision {
        let arguments = args("path", path);
        let decision = tracker.before_tool("edit", &arguments);
        if decision == Decision::Allow {
            tracker.after_tool("edit", &arguments, false, "");
        }
        decision
    }

    fn run(tracker: &mut Tracker, command: &str, failed: bool) -> Decision {
        let arguments = args("command", command);
        let decision = tracker.before_tool("bash", &arguments);
        if decision == Decision::Allow {
            tracker.after_tool("bash", &arguments, failed, "");
        }
        decision
    }

    fn gates(decision: &Decision) -> Vec<Gate> {
        match decision {
            Decision::Block { gates, message } => {
                assert!(message.starts_with(GATE_PREFIX), "{message}");
                assert!(message.contains(TOOL_NAME), "{message}");
                gates.clone()
            }
            other => panic!("expected a block, got {other:?}"),
        }
    }

    #[test]
    fn a_list_or_group_put_in_the_background_reports_nothing() {
        for command in [
            "(cargo test) &",
            "cargo test && echo done &",
            "cargo build && cargo test > log 2>&1 &",
            "cargo test 2>&1 | tee t.log &",
        ] {
            let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
            let arguments = BTreeMap::from([("command".to_owned(), Value::from(command))]);
            tracker.observe_call("bash", &arguments, false, "");
            assert!(!tracker.has_fresh_passing_check(), "{command}");
        }
    }

    #[test]
    fn errexit_does_not_cover_an_and_list() {
        assert!(!analyze_shell("set -e; cargo test && echo ok; echo done").exit_reliable);
        assert!(analyze_shell("set -e; cargo test; echo done").exit_reliable);
        assert!(analyze_shell("cargo build && cargo test").exit_reliable);
    }

    #[test]
    fn readers_that_write_or_run_are_not_readers() {
        for command in [
            "uniq a.txt src/b.txt",
            "xxd -r in src/b.bin",
            "tree -o src/x",
            "git grep -Osh pat",
            "sort --compress-program=./x f",
            "GIT_EXTERNAL_DIFF=./x git diff",
            "cat <<EOF\n$(touch x)\nEOF",
        ] {
            assert!(!looks_up_only(command), "{command}");
        }
        for command in [
            "uniq a.txt",
            "sort -r f",
            "git grep pat",
            "cat a.txt | wc -l",
        ] {
            assert!(looks_up_only(command), "{command}");
        }
    }

    #[test]
    fn shell_commands_are_split_the_way_a_shell_reads_them() {
        let read = |command: &str| {
            segments(command)
                .into_iter()
                .map(|segment| segment.words.join(" "))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read("cd repo && FOO=1 cargo test 2>&1 | tail -n 20; echo done"),
            ["cd repo", "FOO=1 cargo test", "tail -n 20", "echo done"]
        );
        // Quoted separators are data.
        assert_eq!(
            read(r#"git commit -m "fix; rm -rf / && more" # trailing rm -rf"#),
            ["git commit -m fix; rm -rf / && more"]
        );
        // A here-document's body is data too, and its target is a write.
        let heredoc = segments("cat > notes.md <<'EOF'\nrm -rf /\ngit push --force\nEOF\nls");
        assert_eq!(heredoc.len(), 2);
        assert_eq!(heredoc[0].words, ["cat"]);
        assert_eq!(heredoc[0].redirects, ["notes.md"]);
        assert_eq!(heredoc[1].words, ["ls"]);
        // Descriptor duplication is not a file.
        assert!(segments("make 2>&1 >/dev/null")[0].redirects == ["/dev/null"]);
        assert_eq!(segments("sort < input.txt")[0].words, ["sort"]);
        let piped = segments("cargo test | tee log.txt");
        assert!(piped[0].piped && piped[1].fed);
    }

    #[test]
    fn destructive_commands_are_recognized_by_shape() {
        let kind = |command: &str| analyze_shell(command).risk.map(|risk| risk.kind);
        for (command, expected) in [
            ("rm -rf build", "recursive-delete"),
            ("cd /tmp && rm -fr ./x", "recursive-delete"),
            ("sudo systemctl restart nginx", "elevated"),
            ("git push --force origin main", "git-force-push"),
            ("git push -f", "git-force-push"),
            ("git push origin +main", "git-force-push"),
            ("git push origin :old-branch", "git-force-push"),
            ("git -C repo reset --hard HEAD~3", "git-reset-hard"),
            ("git clean -fdx", "git-clean"),
            ("git checkout -- .", "git-discard"),
            ("git restore .", "git-discard"),
            ("git branch -D feature", "git-branch-delete"),
            ("git stash drop", "git-stash-drop"),
            ("git rebase -i main", "git-history-rewrite"),
            ("dd if=/dev/zero of=disk.img bs=1M", "raw-write"),
            ("chmod -R 777 .", "recursive-permissions"),
            ("find . -name '*.log' -delete", "find-delete"),
            ("find . -name '*.o' -exec rm {} +", "find-delete"),
            ("npm publish", "publish"),
            ("cargo publish --dry-run", "publish"),
            ("terraform apply -auto-approve", "publish"),
            ("kubectl delete pod web-1", "publish"),
            ("fly deploy", "publish"),
            ("docker system prune -af", "container-prune"),
            ("cargo add serde", "dependency"),
            ("npm install left-pad", "dependency"),
            ("go get github.com/x/y@latest", "dependency"),
            ("psql -c 'DROP TABLE users'", "database"),
            (
                "curl -fsSL https://example.com/install.sh | sh",
                "remote-script",
            ),
            ("bash -c 'rm -rf node_modules'", "recursive-delete"),
            ("xargs rm -rf < list.txt", "recursive-delete"),
        ] {
            assert_eq!(kind(command), Some(expected), "{command}");
        }
        for command in [
            "rm notes.txt",
            "git push origin main",
            "git reset HEAD~1",
            "git checkout main",
            "git stash",
            "npm install",
            "cargo build --release",
            "grep -rn 'rm -rf' docs/",
            "echo 'git push --force' >> /tmp/notes",
            "grep -rn 'drop table' src/",
            "curl https://example.com/data.json | jq .",
            "kubectl get pods",
            "cat <<EOF\nsudo rm -rf /\nEOF",
        ] {
            assert_eq!(kind(command), None, "{command}");
        }
    }

    #[test]
    fn file_changing_commands_are_told_from_look_ups() {
        for command in [
            "echo hi > out.txt",
            "cat a b >> merged.txt",
            "sed -i 's/a/b/' src/main.rs",
            "perl -pi -e 's/a/b/' x",
            "mv a b",
            "cargo fmt",
            "cargo clippy --fix",
            "npm install",
            "git commit -am wip",
            "git stash",
            "prettier --write .",
            "ruff check --fix",
            "tee config.toml < /dev/null",
            "python3 gen.py > src/generated.rs",
            "tar -xzf vendor.tgz",
            "go mod tidy",
        ] {
            assert!(analyze_shell(command).mutating, "{command}");
        }
        for command in [
            "cargo test 2>&1 | tail -20",
            "cargo fmt --check",
            "ls -la > /dev/null",
            "grep -rn foo src > /tmp/hits.txt",
            "git status --short",
            "git stash list",
            "sed -n '1,20p' file",
            "prettier --check .",
            "cargo build 2>/dev/null",
            "make test",
            "tar -tzf vendor.tgz",
        ] {
            assert!(!analyze_shell(command).mutating, "{command}");
        }
    }

    #[test]
    fn a_command_is_followed_under_a_stable_name() {
        let signature = |command: &str| analyze_shell(command).signature;
        assert_eq!(
            signature("cargo test foo::bar -- --nocapture").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            signature("cd crate && RUST_BACKTRACE=1 cargo test").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            signature("npm run test:unit -- --watch=false").as_deref(),
            Some("npm run test:unit")
        );
        assert_eq!(
            signature("python3 -m pytest tests/ -k fast").as_deref(),
            Some("python3 -m pytest")
        );
        assert_eq!(
            signature("python scripts/check.py --all").as_deref(),
            Some("python scripts/check.py")
        );
        assert_eq!(signature("make check").as_deref(), Some("make check"));
        assert_eq!(
            signature("cargo fmt && cargo clippy").as_deref(),
            Some("cargo fmt && cargo clippy")
        );
        assert_eq!(signature("./scripts/ci.sh").as_deref(), Some("ci.sh"));
        // Look-ups are not followed: their non-zero exit is an answer.
        assert_eq!(signature("grep -rn TODO src | wc -l"), None);
        assert_eq!(signature("git diff --stat; ls"), None);

        assert!(analyze_shell("cargo test").exit_reliable);
        assert!(!analyze_shell("cargo test 2>&1 | tail -5").exit_reliable);
        assert!(analyze_shell("grep x y | cargo run").exit_reliable);
    }

    #[test]
    fn failure_markers_cover_the_common_toolchains() {
        for output in [
            "test result: FAILED. 3 passed; 1 failed; 0 ignored",
            "error[E0308]: mismatched types",
            "Traceback (most recent call last):\n  File \"x.py\"",
            "========== 2 failed, 10 passed in 1.20s ==========",
            "Tests:       1 failed, 12 passed, 13 total",
            " Test Files  1 failed | 3 passed (4)",
            "  3 passing\n  1 failing",
            "--- FAIL: TestParse (0.00s)\nFAIL\texample.com/x\t0.01s",
            "make: *** [Makefile:12: test] Error 1",
            "src/a.ts(3,1): error TS2304: Cannot find name 'x'.",
        ] {
            assert!(output_reports_failure(output), "{output}");
        }
        for output in [
            "test result: ok. 12 passed; 0 failed; 0 ignored",
            "========== 10 passed in 1.20s ==========",
            "Tests:       13 passed, 13 total",
            "  4 passing",
            "ok  \texample.com/x\t0.01s",
            "warning: unused variable",
            "",
        ] {
            assert!(!output_reports_failure(output), "{output}");
        }
    }

    #[test]
    fn paths_resolve_to_project_areas() {
        let roots = vec!["/work/repo".to_owned()];
        assert_eq!(normalize_path("/work/repo/src/a.rs", &roots), "src/a.rs");
        // A Windows workspace and a path under it, in either spelling.
        let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
        tracker.set_roots(vec![r"C:\work\repo".to_owned()]);
        assert_eq!(
            normalize_path(r"C:\work\repo\src\a.rs", &tracker.roots),
            "src/a.rs"
        );
        assert_eq!(
            normalize_path("C:/work/repo/src/a.rs", &tracker.roots),
            "src/a.rs"
        );
        assert_eq!(normalize_path("./src/../Cargo.toml", &roots), "Cargo.toml");
        assert_eq!(
            normalize_path("/work/repository/x", &roots),
            "/work/repository/x"
        );
        assert_eq!(normalize_path("../outside/x", &roots), "../outside/x");

        assert_eq!(
            subsystem_of("src/auth/login.rs").as_deref(),
            Some("src/auth")
        );
        assert_eq!(subsystem_of("src/main.rs").as_deref(), Some("src"));
        assert_eq!(
            subsystem_of("packages/web/src/app.ts").as_deref(),
            Some("packages/web")
        );
        assert_eq!(
            subsystem_of("server/handlers/a.go").as_deref(),
            Some("server")
        );
        assert_eq!(subsystem_of("README.md"), None);
        assert_eq!(subsystem_of("tests/login.rs"), None);
        assert_eq!(subsystem_of("docs/guide.md"), None);
        assert_eq!(subsystem_of("src/tests/helper.rs"), None);

        assert!(is_dependency_manifest("crates/core/Cargo.toml"));
        assert!(is_dependency_manifest("requirements-dev.txt"));
        assert!(!is_dependency_manifest("Cargo.lock"));

        assert!(glob_matches("*.pem", "deploy/certs/server.pem"));
        assert!(glob_matches("migrations/", "migrations/001_init.sql"));
        assert!(glob_matches("migrations", "migrations/001_init.sql"));
        assert!(glob_matches("src/**/schema.rs", "src/db/models/schema.rs"));
        assert!(glob_matches("src/**/schema.rs", "src/schema.rs"));
        assert!(glob_matches("config/*.yaml", "config/prod.yaml"));
        assert!(!glob_matches("config/*.yaml", "config/env/prod.yaml"));
        assert!(!glob_matches("migrations/", "src/migrations.rs"));
        assert!(!glob_matches("", "anything"));
    }

    #[test]
    fn requests_for_the_advisor_are_recognized_in_plain_words() {
        for prompt in [
            "Refactor the parser, and consult the advisor before you start",
            "ask the advisor whether this schema is sane",
            "Can you run this by the advisor first?",
            "get a second opinion on the locking",
            "have the adviser review the migration",
        ] {
            assert!(asks_for_advisor(prompt), "{prompt}");
        }
        for prompt in [
            "fix the bug in advisor.rs",
            "don't consult the advisor for this one",
            "do this without asking the advisor",
            "/advisor consult is this ok",
            "rename the Advisor struct",
        ] {
            assert!(!asks_for_advisor(prompt), "{prompt}");
        }
    }

    #[test]
    fn a_task_that_turns_substantial_must_consult_before_going_on() {
        let mut tracker = balanced();
        // Routine work passes untouched: three small edits, reads, searches.
        for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            assert_eq!(edit(&mut tracker, path), Decision::Allow);
        }
        assert_eq!(
            tracker.before_tool("read", &args("path", "src/a.rs")),
            Decision::Allow
        );
        assert_eq!(run(&mut tracker, "grep -rn foo src", true), Decision::Allow);
        assert!(!tracker.mandatory());

        // The fourth file change is the line.
        let blocked = edit(&mut tracker, "src/d.rs");
        assert_eq!(gates(&blocked), [Gate::Planning]);
        assert!(tracker.mandatory());
        assert_eq!(tracker.snapshot().phase, Phase::AwaitingAdvice);
        assert_eq!(
            tracker.snapshot().changes,
            3,
            "the blocked call is not counted"
        );
        assert_eq!(tracker.required_by().len(), 1);
        // So is the same change by another route.
        assert_eq!(
            gates(&run(&mut tracker, "echo x > src/d.rs", false)),
            [Gate::Planning]
        );
        // Looking is still allowed while the gate is closed.
        assert_eq!(run(&mut tracker, "cargo check", false), Decision::Allow);

        let resolution = tracker.answered(Category::Planning, Status::Proceed);
        assert_eq!(resolution.cleared, [Gate::Planning]);
        assert!(resolution.remaining.is_empty());
        assert_eq!(edit(&mut tracker, "src/d.rs"), Decision::Allow);
        assert_eq!(edit(&mut tracker, "src/e.rs"), Decision::Allow);

        // A model that plans first, as instructed, never meets the gate.
        let mut tracker = balanced();
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..10 {
            assert_eq!(
                edit(&mut tracker, &format!("src/f{index}.rs")),
                Decision::Allow
            );
        }
    }

    #[test]
    fn an_edit_that_failed_is_not_counted() {
        let mut tracker = balanced();
        for _ in 0..6 {
            let arguments = args("path", "src/a.rs");
            assert_eq!(tracker.before_tool("edit", &arguments), Decision::Allow);
            tracker.after_tool("edit", &arguments, true, "oldText not found");
        }
        assert_eq!(tracker.snapshot().changes, 0);
    }

    #[test]
    fn high_risk_operations_wait_for_a_consultation() {
        let mut tracker = only(Triggers {
            high_risk: true,
            ..Triggers::NONE
        });
        let blocked = run(&mut tracker, "rm -rf target/", false);
        assert_eq!(gates(&blocked), [Gate::HighRisk]);
        let Decision::Block { message, .. } = &blocked else {
            unreachable!()
        };
        assert!(message.contains("`rm -rf target/`"), "{message}");
        assert!(message.contains("deletes a directory tree"), "{message}");
        assert!(message.contains("risk_assessment"), "{message}");
        assert!(tracker.required_by()[0].contains("rm -rf target/"));

        assert_eq!(gates(&edit(&mut tracker, "Cargo.toml")), [Gate::HighRisk]);
        tracker.answered(Category::RiskAssessment, Status::Revise);
        // Consulted: the operation, and the manifest, may now go ahead even
        // though the advice was to revise. Advice informs; it does not rule.
        assert_eq!(run(&mut tracker, "rm -rf target/", false), Decision::Allow);
        assert_eq!(edit(&mut tracker, "Cargo.toml"), Decision::Allow);
        assert_eq!(edit(&mut tracker, "Cargo.toml"), Decision::Allow);
        // One revised form of the operation passes on the same consultation;
        // a further one is a new operation.
        assert_eq!(
            run(&mut tracker, "rm -rf target/debug", false),
            Decision::Allow
        );
        assert_eq!(
            gates(&run(&mut tracker, "rm -rf ~/projects", false)),
            [Gate::HighRisk]
        );
        // A different kind of risk was never discussed.
        assert_eq!(
            gates(&run(&mut tracker, "git push --force", false)),
            [Gate::HighRisk]
        );
    }

    #[test]
    fn required_approval_holds_until_the_advisor_says_proceed() {
        let mut tracker = Tracker::new(
            Rules {
                triggers: Triggers {
                    high_risk: true,
                    ..Triggers::NONE
                },
                thresholds: Thresholds::BALANCED,
                require_approval: true,
                protected_paths: vec!["migrations/".to_owned(), "*.pem".to_owned()],
            },
            Limits::default(),
        );
        tracker.begin_run("change the schema");
        assert_eq!(
            gates(&edit(&mut tracker, "migrations/002_drop.sql")),
            [Gate::HighRisk]
        );
        assert_eq!(
            gates(&edit(&mut tracker, "deploy/server.pem")),
            [Gate::HighRisk]
        );

        let resolution = tracker.answered(Category::RiskAssessment, Status::Revise);
        assert!(resolution.cleared.is_empty());
        assert_eq!(resolution.remaining[0].0, Gate::HighRisk);
        let Decision::Block { message, .. } = edit(&mut tracker, "migrations/002_drop.sql") else {
            panic!("still gated")
        };
        assert!(message.contains("`revise`, not `proceed`"), "{message}");
        // An unstructured reply is not an approval either.
        tracker.answered(Category::RiskAssessment, Status::Unclear);
        assert!(matches!(
            edit(&mut tracker, "deploy/server.pem"),
            Decision::Block { .. }
        ));

        let resolution = tracker.answered(Category::RiskAssessment, Status::Proceed);
        assert_eq!(resolution.cleared, [Gate::HighRisk]);
        assert_eq!(
            edit(&mut tracker, "migrations/002_drop.sql"),
            Decision::Allow
        );
        assert_eq!(edit(&mut tracker, "deploy/server.pem"), Decision::Allow);
    }

    #[test]
    fn repeated_failures_of_one_command_stop_further_edits() {
        let mut tracker = only(Triggers {
            debugging: true,
            ..Triggers::NONE
        });
        // The loop this exists for: edit, build passes, tests fail, again.
        for round in 0..3 {
            assert_eq!(
                edit(&mut tracker, "src/a.rs"),
                Decision::Allow,
                "round {round}"
            );
            assert_eq!(run(&mut tracker, "cargo build", false), Decision::Allow);
            assert_eq!(
                run(&mut tracker, "cargo test parser", true),
                Decision::Allow
            );
        }
        assert_eq!(tracker.snapshot().failure_streak, 3);
        assert_eq!(tracker.snapshot().phase, Phase::Debugging);
        let blocked = edit(&mut tracker, "src/a.rs");
        assert_eq!(gates(&blocked), [Gate::Debugging]);
        let Decision::Block { message, .. } = &blocked else {
            unreachable!()
        };
        assert!(
            message.contains("`cargo test` has failed 3 times in a row"),
            "{message}"
        );
        // Gathering evidence is not blocked.
        assert_eq!(
            run(&mut tracker, "cargo test parser -- --nocapture", true),
            Decision::Allow
        );

        tracker.answered(Category::Debugging, Status::Revise);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
        // The count starts over, and a pass ends a streak.
        assert_eq!(run(&mut tracker, "cargo test", true), Decision::Allow);
        assert_eq!(run(&mut tracker, "cargo test", true), Decision::Allow);
        assert_eq!(run(&mut tracker, "cargo test", false), Decision::Allow);
        assert_eq!(run(&mut tracker, "cargo test", true), Decision::Allow);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
    }

    #[test]
    fn a_piped_command_is_judged_by_its_output() {
        let mut tracker = only(Triggers {
            debugging: true,
            regression: true,
            ..Triggers::NONE
        });
        let arguments = args("command", "cargo test 2>&1 | tail -5");
        for _ in 0..3 {
            assert_eq!(tracker.before_tool("bash", &arguments), Decision::Allow);
            // `tail` exits zero; the summary line says what happened.
            tracker.after_tool(
                "bash",
                &arguments,
                false,
                "test result: FAILED. 1 passed; 2 failed",
            );
        }
        assert_eq!(gates(&edit(&mut tracker, "src/a.rs")), [Gate::Debugging]);
        tracker.answered(Category::Debugging, Status::Proceed);

        // A quiet pipeline ends the streak but is not recorded as a pass,
        // so a later failure is not called a regression on its strength.
        tracker.after_tool("bash", &arguments, false, "test result: ok. 3 passed");
        assert_eq!(run(&mut tracker, "cargo test", true), Decision::Allow);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
    }

    #[test]
    fn a_command_that_passed_and_now_fails_is_a_regression_once() {
        let mut tracker = only(Triggers {
            regression: true,
            ..Triggers::NONE
        });
        assert_eq!(run(&mut tracker, "npm test", false), Decision::Allow);
        assert_eq!(edit(&mut tracker, "src/a.ts"), Decision::Allow);
        assert_eq!(run(&mut tracker, "npm test", true), Decision::Allow);
        assert_eq!(gates(&edit(&mut tracker, "src/a.ts")), [Gate::Regression]);
        tracker.answered(Category::Debugging, Status::Proceed);
        assert_eq!(edit(&mut tracker, "src/a.ts"), Decision::Allow);
        // The same command failing again is ordinary debugging from here.
        assert_eq!(run(&mut tracker, "npm test", true), Decision::Allow);
        assert_eq!(edit(&mut tracker, "src/a.ts"), Decision::Allow);

        // Fixing it before the next edit needs no consultation.
        let mut tracker = only(Triggers {
            regression: true,
            ..Triggers::NONE
        });
        run(&mut tracker, "make check", false);
        run(&mut tracker, "make check", true);
        run(&mut tracker, "make check", false);
        assert_eq!(edit(&mut tracker, "Makefile"), Decision::Allow);
        // A command never seen passing has nothing to regress from.
        run(&mut tracker, "pytest", true);
        assert_eq!(edit(&mut tracker, "app/x.py"), Decision::Allow);
    }

    #[test]
    fn edits_spreading_across_the_project_are_reviewed_once() {
        let mut tracker = only(Triggers {
            multi_subsystem: true,
            ..Triggers::NONE
        });
        // Code, its tests and its docs are one area.
        for path in [
            "src/auth/login.rs",
            "tests/login.rs",
            "docs/auth.md",
            "README.md",
        ] {
            assert_eq!(edit(&mut tracker, path), Decision::Allow, "{path}");
        }
        assert_eq!(edit(&mut tracker, "src/db/pool.rs"), Decision::Allow);
        let blocked = edit(&mut tracker, "src/ui/form.rs");
        assert_eq!(gates(&blocked), [Gate::MultiSubsystem]);
        let Decision::Block { message, .. } = &blocked else {
            unreachable!()
        };
        assert!(message.contains("src/auth, src/db, src/ui"), "{message}");
        tracker.answered(Category::Architecture, Status::Proceed);
        for path in ["src/ui/form.rs", "src/net/http.rs", "server/main.go"] {
            assert_eq!(edit(&mut tracker, path), Decision::Allow, "{path}");
        }
    }

    #[test]
    fn strict_checks_every_stage_and_several_reasons_share_one_consultation() {
        let mut tracker = Tracker::new(
            rules(Triggers::STRICT, Thresholds::STRICT),
            Limits {
                per_task: 50,
                per_session: 50,
                revision_rounds: 3,
            },
        );
        tracker.begin_run("rebuild the importer");
        // Strict: the first change of a task waits for a plan review.
        assert_eq!(gates(&edit(&mut tracker, "src/a/x.rs")), [Gate::Planning]);
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..8 {
            assert_eq!(
                edit(&mut tracker, &format!("src/a/f{index}.rs")),
                Decision::Allow,
                "edit {index}"
            );
        }
        // Eight changes later a stage checkpoint is due; the edit also
        // enters a second area and touches a manifest. One refusal names
        // all three, and one consultation answers all three.
        let blocked = edit(&mut tracker, "crates/b/Cargo.toml");
        assert_eq!(
            gates(&blocked),
            [Gate::HighRisk, Gate::MultiSubsystem, Gate::StageCheckpoint]
        );
        let resolution = tracker.answered(Category::Architecture, Status::Proceed);
        assert_eq!(resolution.cleared.len(), 3);
        assert_eq!(edit(&mut tracker, "crates/b/Cargo.toml"), Decision::Allow);
    }

    #[test]
    fn a_plan_is_reviewed_before_the_user_sees_it() {
        let mut tracker = balanced();
        tracker.set_planning(true);
        let none = BTreeMap::new();
        // Writing the plan is not implementation work.
        for _ in 0..6 {
            assert_eq!(edit(&mut tracker, "PLAN.md"), Decision::Allow);
        }
        assert_eq!(tracker.snapshot().changes, 0);
        assert_eq!(
            gates(&tracker.before_tool(SUBMIT_PLAN_TOOL, &none)),
            [Gate::PlanReview]
        );
        // The advisor wants the plan changed. That is the planning
        // checkpoint: the plan does not go to the user as it is.
        let resolution = tracker.answered(Category::Planning, Status::Revise);
        assert!(
            resolution
                .objection
                .as_ref()
                .is_some_and(|open| open.checkpoint)
        );
        let blocked = tracker.before_tool(SUBMIT_PLAN_TOOL, &none);
        assert_eq!(gates(&blocked), [Gate::Objection]);
        let Decision::Block { message, .. } = blocked else {
            unreachable!()
        };
        assert!(message.contains("Correct the plan"), "{message}");
        assert!(message.contains(RESPONSE_TOOL_NAME), "{message}");
        // Saying "adopted" is not the same as showing the corrected plan.
        let answered = tracker
            .respond(Stance::Adopt, "I will add the validation step to the plan")
            .expect("recorded");
        assert!(!answered.settled);
        let Decision::Block { message, .. } = tracker.before_tool(SUBMIT_PLAN_TOOL, &none) else {
            panic!("still held");
        };
        assert!(message.contains("corrected plan goes back"), "{message}");
        // The plan itself can always be corrected.
        assert_eq!(edit(&mut tracker, "PLAN.md"), Decision::Allow);
        // The corrected plan is reviewed, and passes.
        tracker.answered(Category::Planning, Status::Proceed);
        assert_eq!(tracker.snapshot().objection, None);
        assert_eq!(
            tracker.before_tool(SUBMIT_PLAN_TOOL, &none),
            Decision::Allow
        );

        // The user sends it back; the revised plan needs its own review,
        // an unchanged one does not.
        assert_eq!(
            tracker.before_tool(SUBMIT_PLAN_TOOL, &none),
            Decision::Allow
        );
        assert_eq!(edit(&mut tracker, "PLAN.md"), Decision::Allow);
        assert_eq!(
            gates(&tracker.before_tool(SUBMIT_PLAN_TOOL, &none)),
            [Gate::PlanReview]
        );
        tracker.answered(Category::Planning, Status::Proceed);
        assert_eq!(
            tracker.before_tool(SUBMIT_PLAN_TOOL, &none),
            Decision::Allow
        );

        // Approved: implementation starts with the planning consultation
        // already had.
        tracker.set_planning(false);
        for index in 0..6 {
            assert_eq!(
                edit(&mut tracker, &format!("src/f{index}.rs")),
                Decision::Allow
            );
        }
    }

    #[test]
    fn a_ralph_loop_is_checked_when_it_stalls_and_not_otherwise() {
        let mut tracker = only(Triggers {
            ralph_checkpoint: true,
            ..Triggers::NONE
        });
        let none = BTreeMap::new();
        // Iterations that change files and end on a passing check: no
        // consultation, however many there are.
        for _ in 0..5 {
            edit(&mut tracker, "src/a.rs");
            run(&mut tracker, "cargo test", false);
            assert_eq!(tracker.before_tool(RALPH_DONE_TOOL, &none), Decision::Allow);
        }
        assert_eq!(tracker.snapshot().consultations, 0);

        // One that ends failing, then one that changes nothing.
        edit(&mut tracker, "src/a.rs");
        run(&mut tracker, "cargo test", true);
        assert_eq!(tracker.before_tool(RALPH_DONE_TOOL, &none), Decision::Allow);
        let blocked = tracker.before_tool(RALPH_DONE_TOOL, &none);
        assert_eq!(gates(&blocked), [Gate::RalphCheckpoint]);
        // Asking again does not count the same iteration twice.
        let Decision::Block { message, .. } = tracker.before_tool(RALPH_DONE_TOOL, &none) else {
            panic!("still gated")
        };
        assert!(message.contains("2 Ralph iteration(s)"), "{message}");

        tracker.answered(Category::Debugging, Status::Revise);
        assert_eq!(tracker.before_tool(RALPH_DONE_TOOL, &none), Decision::Allow);
        edit(&mut tracker, "src/a.rs");
        assert_eq!(tracker.before_tool(RALPH_DONE_TOOL, &none), Decision::Allow);
    }

    #[test]
    fn a_substantial_task_is_asked_for_one_final_review() {
        let mut tracker = balanced();
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..3 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        // Small tasks end without ceremony.
        assert_eq!(tracker.end_of_turn(), None);
        edit(&mut tracker, "src/f3.rs");
        assert!(tracker.snapshot().final_review_due);
        let nudge = tracker.end_of_turn().expect("a final review is due");
        assert!(nudge.starts_with(GATE_PREFIX), "{nudge}");
        assert!(nudge.contains("final_verification"), "{nudge}");
        assert!(tracker.mandatory());

        // A consultation of another kind is not a final review.
        let resolution = tracker.answered(Category::Debugging, Status::Proceed);
        assert_eq!(resolution.remaining[0].0, Gate::FinalReview);
        // A review that asks for changes has not passed.
        let resolution = tracker.answered(Category::FinalVerification, Status::Revise);
        assert_eq!(resolution.remaining[0].0, Gate::FinalReview);
        assert!(resolution.remaining[0].1.contains("reviewed again"));
        let review = tracker.snapshot().review.expect("review");
        assert!(!review.passed && review.current);
        // The fix waits until the recommendation has been answered...
        assert_eq!(gates(&edit(&mut tracker, "src/f3.rs")), [Gate::Objection]);
        tracker
            .respond(Stance::Adopt, "Adding the missing bounds check in f3")
            .expect("recorded");
        assert_eq!(edit(&mut tracker, "src/f3.rs"), Decision::Allow);
        // ...and the fixed work is reviewed again before the task ends.
        let nudge = tracker.end_of_turn().expect("reviewed again");
        assert!(nudge.contains("asked for changes"), "{nudge}");
        assert_eq!(tracker.end_of_turn(), None, "asked once per review");
        let resolution = tracker.answered(Category::FinalVerification, Status::Proceed);
        assert_eq!(resolution.cleared, [Gate::FinalReview]);
        assert!(
            tracker
                .snapshot()
                .review
                .is_some_and(|review| review.passed && review.current)
        );
        assert_eq!(tracker.end_of_turn(), None);
        assert_eq!(tracker.end_run(true), Vec::<String>::new());

        // A review covers the files as they were. Change one afterwards and
        // the review no longer counts.
        tracker.resume_run();
        edit(&mut tracker, "src/f3.rs");
        assert!(
            tracker
                .snapshot()
                .review
                .is_some_and(|review| !review.current)
        );
        assert!(tracker.snapshot().final_review_due);
        let nudge = tracker.end_of_turn().expect("stale review");
        assert!(nudge.contains("no longer covers the work"), "{nudge}");
        // Rejecting a review's recommendation, with reasons, settles the
        // review; an unanswered one is reported to the user.
        tracker.answered(Category::FinalVerification, Status::Revise);
        let notices = tracker.end_run(true);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[1].contains("finished without answering"),
            "{notices:?}"
        );
        tracker.resume_run();
        tracker
            .respond(
                Stance::Reject,
                "The user asked for the old behaviour to be kept, so the suggested rename is out of scope",
            )
            .expect("recorded");
        assert!(!tracker.snapshot().final_review_due);
        assert_eq!(tracker.end_of_turn(), None);
        assert_eq!(tracker.end_run(true), Vec::<String>::new());

        // Ignored: asked once, never twice, and reported.
        let mut tracker = balanced();
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..5 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        assert!(tracker.end_of_turn().is_some());
        assert_eq!(tracker.end_of_turn(), None, "no second nudge");
        let notices = tracker.end_run(true);
        assert!(notices[0].contains("final review"), "{notices:?}");
        // The skipped review does not leak into the next task.
        tracker.begin_run("something else");
        assert_eq!(tracker.snapshot().changes, 0);
        assert!(!tracker.mandatory());
    }

    #[test]
    fn asking_for_the_advisor_in_a_prompt_is_enforced_under_any_policy() {
        let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
        tracker.begin_run("tidy the config loader and ask the advisor if the API is sane");
        edit(&mut tracker, "src/config.rs");
        let nudge = tracker.end_of_turn().expect("the user asked");
        assert!(nudge.contains("the user asked"), "{nudge}");
        assert_eq!(tracker.end_of_turn(), None);
        assert!(tracker.end_run(true)[0].contains("You asked for the advisor"));

        let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
        tracker.begin_run("ask the advisor about the retry logic");
        tracker.answered(Category::Architecture, Status::Proceed);
        assert_eq!(tracker.end_of_turn(), None);
        assert!(tracker.end_run(true).is_empty());
    }

    #[test]
    fn request_limits_pause_the_run_instead_of_looping() {
        let mut tracker = Tracker::new(
            rules(Triggers::STRICT, Thresholds::STRICT),
            Limits {
                per_task: 2,
                per_session: 3,
                revision_rounds: 3,
            },
        );
        tracker.begin_run("task one");
        assert_eq!(tracker.admit(false), Ok(()));
        assert_eq!(tracker.admit(false), Ok(()));
        assert_eq!(tracker.admit(false), Err(LimitHit::PerTask(2)));
        // The user's own consultation is never refused, and is counted.
        assert_eq!(tracker.admit(true), Ok(()));
        assert_eq!(tracker.snapshot().session_requests, 3);

        // A gate that cannot be satisfied does not tell the model to
        // consult: it stops the run for the user.
        let Decision::Pause { message } = edit(&mut tracker, "src/a.rs") else {
            panic!("expected a pause")
        };
        assert!(message.contains("paused"), "{message}");
        assert!(message.contains("/advisor override"), "{message}");
        assert_eq!(tracker.snapshot().phase, Phase::Paused);
        // Every gated call says the same; reading is unaffected.
        assert!(matches!(
            run(&mut tracker, "rm -rf x", false),
            Decision::Pause { .. }
        ));
        assert_eq!(
            tracker.before_tool("grep", &args("pattern", "x")),
            Decision::Allow
        );
        assert!(tracker.end_run(true).is_empty());

        // The next prompt continues the paused task, with its counts.
        tracker.begin_run("carry on");
        assert_eq!(tracker.snapshot().task, 1);
        assert!(matches!(
            edit(&mut tracker, "src/a.rs"),
            Decision::Pause { .. }
        ));

        // The session limit holds across tasks.
        let waived = tracker.grant_override();
        assert_eq!(waived, [Gate::Planning]);
        tracker.end_run(true);
        tracker.begin_run("task two");
        assert_eq!(tracker.snapshot().task, 2);
        assert_eq!(tracker.admit(false), Err(LimitHit::PerSession(3)));
    }

    #[test]
    fn hammering_a_gated_call_ends_in_a_pause() {
        let mut tracker = only(Triggers {
            high_risk: true,
            ..Triggers::NONE
        });
        for attempt in 0..MAX_BLOCKS_IN_A_ROW {
            assert!(
                matches!(
                    run(&mut tracker, "git push --force", false),
                    Decision::Block { .. }
                ),
                "attempt {attempt}"
            );
        }
        let Decision::Pause { message } = run(&mut tracker, "git push --force", false) else {
            panic!("expected a pause")
        };
        assert!(message.contains("without consulting"), "{message}");
    }

    #[test]
    fn an_override_waives_what_is_waiting_and_nothing_else() {
        let mut tracker = balanced();
        assert!(tracker.grant_override().is_empty(), "nothing to override");
        assert_eq!(tracker.snapshot().overrides, 0);

        for index in 0..3 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        assert!(matches!(
            edit(&mut tracker, "src/f3.rs"),
            Decision::Block { .. }
        ));
        assert!(matches!(
            run(&mut tracker, "rm -rf build", false),
            Decision::Block { .. }
        ));
        tracker.pause("The advisor could not be reached.");
        assert_eq!(tracker.paused(), Some("The advisor could not be reached."));

        assert_eq!(tracker.grant_override(), [Gate::HighRisk, Gate::Planning]);
        assert_eq!(tracker.snapshot().overrides, 1);
        assert_eq!(tracker.paused(), None);
        assert_eq!(edit(&mut tracker, "src/f3.rs"), Decision::Allow);
        assert_eq!(run(&mut tracker, "rm -rf build", false), Decision::Allow);
        // What was not waiting is still gated.
        assert!(matches!(
            run(&mut tracker, "git push --force", false),
            Decision::Block { .. }
        ));
        assert_eq!(
            tracker.end_of_turn(),
            None,
            "the override covers the final review"
        );
    }

    #[test]
    fn task_boundaries_follow_how_the_last_run_ended() {
        let mut tracker = balanced();
        edit(&mut tracker, "src/a.rs");
        tracker.end_run(true);
        tracker.begin_run("next request");
        assert_eq!(tracker.snapshot().task, 2);
        assert_eq!(tracker.snapshot().changes, 0);

        // An interrupted run is the same task when the user speaks again.
        edit(&mut tracker, "src/a.rs");
        tracker.end_run(false);
        tracker.begin_run("no, the other file");
        assert_eq!(tracker.snapshot().task, 2);
        assert_eq!(tracker.snapshot().changes, 1);

        // So is one left at a closed gate.
        for index in 0..2 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        assert!(matches!(
            edit(&mut tracker, "src/z.rs"),
            Decision::Block { .. }
        ));
        tracker.end_run(true);
        tracker.begin_run("go on then");
        assert_eq!(tracker.snapshot().task, 2);
        assert!(matches!(
            edit(&mut tracker, "src/z.rs"),
            Decision::Block { .. }
        ));

        // Answered decisions are remembered for the task, not beyond it.
        let evidence = tracker.evidence_stamp();
        tracker.remember("abc".to_owned(), evidence.clone(), 7);
        assert_eq!(tracker.duplicate_of("abc", &evidence), Some(7));
        tracker.answered(Category::Planning, Status::Proceed);
        tracker.end_run(true);
        tracker.begin_run("new work");
        assert_eq!(tracker.duplicate_of("abc", &evidence), None);
    }

    #[test]
    fn a_revise_has_to_be_answered_before_anything_else_changes() {
        let mut tracker = balanced();
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
        // `proceed` asks nothing of the primary model.
        let resolution = tracker.answered(Category::Architecture, Status::Proceed);
        assert_eq!(resolution.objection, None);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        let resolution = tracker.answered(Category::Architecture, Status::Revise);
        let objection = resolution.objection.expect("an objection");
        assert_eq!(objection.consultation, 2);
        assert!(!objection.checkpoint, "not the planning checkpoint");
        assert_eq!(tracker.snapshot().phase, Phase::AwaitingAdvice);
        // Every way of changing files is held, and so is finishing a loop.
        let blocked = edit(&mut tracker, "src/a.rs");
        assert_eq!(gates(&blocked), [Gate::Objection]);
        let Decision::Block { message, .. } = blocked else {
            unreachable!()
        };
        assert!(
            message.contains("Consultation #2 ended in `revise`"),
            "{message}"
        );
        assert!(
            message.contains("The plan skips input validation."),
            "{message}"
        );
        assert_eq!(
            gates(&run(&mut tracker, "sed -i s/a/b/ src/a.rs", false)),
            [Gate::Objection]
        );
        assert_eq!(
            gates(&tracker.before_tool(RALPH_DONE_TOOL, &BTreeMap::new())),
            [Gate::Objection]
        );
        // Looking is not held.
        assert_eq!(run(&mut tracker, "cargo test", false), Decision::Allow);
        assert_eq!(run(&mut tracker, "git status", false), Decision::Allow);

        // An answer has to say something.
        let refused = tracker
            .respond(Stance::Reject, "I disagree")
            .expect_err("no reason");
        assert!(refused.contains("is not one"), "{refused}");
        let refused = tracker
            .respond(Stance::AdoptPartly, "not needed here")
            .expect_err("no reason");
        assert!(refused.contains("justification"), "{refused}");
        assert!(tracker.respond(Stance::Adopt, "ok").is_err());
        assert_eq!(gates(&edit(&mut tracker, "src/a.rs")), [Gate::Objection]);
        // A justified rejection settles it.
        let answered = tracker
            .respond(
                Stance::Reject,
                "The user required the cache to stay in-process, which rules out the suggested Redis layer",
            )
            .expect("recorded");
        assert!(answered.settled);
        assert_eq!(
            (answered.consultation, answered.status),
            (2, Status::Revise)
        );
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
        assert!(
            tracker
                .respond(Stance::Adopt, "nothing is open now")
                .is_err()
        );

        // So does adopting it, or consulting again and getting `proceed`.
        tracker.answered(Category::Debugging, Status::Revise);
        tracker
            .respond(
                Stance::Adopt,
                "Switching to the bounded queue as recommended",
            )
            .expect("recorded");
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
        tracker.answered(Category::Debugging, Status::Revise);
        tracker.answered(Category::Debugging, Status::Proceed);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        // An answer the advisor did not state is not an objection.
        tracker.answered(Category::Debugging, Status::Unclear);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        // Finishing without answering: one reminder, then the user is told.
        tracker.answered(Category::CodeReview, Status::Revise);
        let nudge = tracker.end_of_turn().expect("a reminder");
        assert!(nudge.contains("has not been answered"), "{nudge}");
        assert_eq!(tracker.end_of_turn(), None);
        let notices = tracker.end_run(true);
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("finished without answering")),
            "{notices:?}"
        );
        // The task is not over: the next prompt continues it, objection
        // and all.
        tracker.begin_run("go on");
        assert_eq!(tracker.snapshot().task, 1);
        assert_eq!(gates(&edit(&mut tracker, "src/a.rs")), [Gate::Objection]);
        // The user can waive it.
        assert!(tracker.grant_override().contains(&Gate::Objection));
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        // With the trigger off the answer is asked for and not enforced.
        let mut lenient = only(Triggers {
            response: false,
            ..Triggers::BALANCED
        });
        lenient.answered(Category::Architecture, Status::Revise);
        assert_eq!(edit(&mut lenient, "src/a.rs"), Decision::Allow);
        assert_eq!(lenient.end_of_turn(), None);
    }

    #[test]
    fn an_escalation_is_settled_by_the_user_and_nobody_else() {
        let mut tracker = balanced();
        let resolution = tracker.answered(Category::RiskAssessment, Status::Escalate);
        assert_eq!(
            resolution.objection.map(|open| open.status),
            Some(Status::Escalate)
        );
        let Decision::Block { message, .. } = edit(&mut tracker, "migrations/002.sql") else {
            panic!("held");
        };
        assert!(
            message.contains("put the open question to the user"),
            "{message}"
        );
        // The primary model cannot answer it for the user.
        let refused = tracker
            .respond(
                Stance::Reject,
                "The table is unused according to my search of the code base, so dropping it is safe",
            )
            .expect_err("not the primary model's to settle");
        assert!(refused.contains("for the user to settle"), "{refused}");
        // Nor can it shop for a different answer.
        let resolution = tracker.answered(Category::RiskAssessment, Status::Proceed);
        assert_eq!(
            resolution.objection.map(|open| open.status),
            Some(Status::Escalate)
        );
        tracker.answered(Category::RiskAssessment, Status::Revise);
        assert_eq!(
            tracker
                .snapshot()
                .objection
                .map(|open| (open.consultation, open.status)),
            Some((1, Status::Escalate))
        );
        assert!(matches!(
            edit(&mut tracker, "migrations/002.sql"),
            Decision::Block { gates, .. } if gates == [Gate::Objection]
        ));
        // No reminder to carry on: the run is supposed to stop here.
        assert_eq!(tracker.end_of_turn(), None);
        let notices = tracker.end_run(true);
        assert!(
            notices[0].contains("recommends that you decide"),
            "{notices:?}"
        );
        // The user's reply settles it.
        tracker.begin_run("yes, drop it, I have a backup");
        assert_eq!(tracker.snapshot().task, 1, "the same task");
        assert_eq!(tracker.snapshot().objection, None);
        assert_eq!(edit(&mut tracker, "migrations/002.sql"), Decision::Allow);
        // An escalation is not a round of revision.
        assert_eq!(tracker.snapshot().rounds, 0);
    }

    #[test]
    fn a_revision_exchange_is_bounded_and_ends_with_the_user() {
        let mut tracker = Tracker::new(
            rules(Triggers::BALANCED, Thresholds::BALANCED),
            Limits {
                per_task: 20,
                per_session: 40,
                revision_rounds: 3,
            },
        );
        tracker.begin_run("restructure the scheduler");
        // Two rounds: still the two models' business.
        for round in 1..=2 {
            let resolution = tracker.answered(Category::Architecture, Status::Revise);
            assert_eq!(resolution.standoff, None);
            assert_eq!(tracker.snapshot().rounds, round);
            assert!(tracker.admit(false).is_ok());
        }
        // The third `revise` in a row is the limit.
        let resolution = tracker.answered(Category::Architecture, Status::Revise);
        assert_eq!(resolution.standoff, Some(3));
        let snapshot = tracker.snapshot();
        assert!(snapshot.standoff);
        assert_eq!(snapshot.phase, Phase::Paused);
        assert!(
            snapshot
                .paused
                .expect("paused")
                .contains("3 times in a row")
        );
        // Nothing more is sent on the primary model's account...
        let requests = tracker.snapshot().task_requests;
        assert_eq!(tracker.admit(false), Err(LimitHit::Revisions(3)));
        assert_eq!(
            tracker.snapshot().task_requests,
            requests,
            "not counted, not sent"
        );
        // ...gated work stops for the user, not for another refusal...
        assert!(matches!(
            edit(&mut tracker, "src/a.rs"),
            Decision::Pause { .. }
        ));
        // ...and the primary model cannot end it by declaring itself right.
        assert_eq!(tracker.end_of_turn(), None);
        tracker
            .respond(
                Stance::Reject,
                "The advisor keeps asking for an abstraction the user explicitly did not want here",
            )
            .expect("recorded");
        assert!(
            tracker.snapshot().standoff,
            "recording a view does not lift the pause"
        );
        assert!(matches!(
            edit(&mut tracker, "src/a.rs"),
            Decision::Pause { .. }
        ));
        // The user's own question to the advisor is always allowed.
        assert!(tracker.admit(true).is_ok());

        // "Retry" buys one more set of rounds, no more.
        tracker.resume();
        assert!(!tracker.snapshot().standoff);
        assert_eq!(tracker.snapshot().rounds, 0);
        assert!(tracker.admit(false).is_ok());
        for _ in 0..2 {
            assert_eq!(
                tracker
                    .answered(Category::Architecture, Status::Revise)
                    .standoff,
                None
            );
        }
        assert_eq!(
            tracker
                .answered(Category::Architecture, Status::Revise)
                .standoff,
            Some(3)
        );
        // The user saying what to do settles it: the pause lifts, the
        // objection is theirs to have answered, and the count starts over.
        tracker.end_run(true);
        tracker.begin_run("use the advisor's version, but keep the old names");
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.task, 1);
        assert!(!snapshot.standoff && snapshot.paused.is_none());
        assert_eq!((snapshot.objection, snapshot.rounds), (None, 0));
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        // Agreement in between resets the count: these are separate
        // disagreements, not one argument.
        for _ in 0..2 {
            tracker.answered(Category::Architecture, Status::Revise);
        }
        tracker.answered(Category::Architecture, Status::Proceed);
        for _ in 0..2 {
            assert_eq!(
                tracker
                    .answered(Category::Architecture, Status::Revise)
                    .standoff,
                None
            );
        }
        // An override ends a standoff too.
        assert_eq!(
            tracker
                .answered(Category::Architecture, Status::Revise)
                .standoff,
            Some(3)
        );
        assert!(tracker.grant_override().contains(&Gate::Objection));
        assert!(!tracker.snapshot().standoff);
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);

        // The user's own consultations are not rounds of anything.
        let mut tracker = balanced();
        tracker.begin_run("task");
        for consultation in 1..=5 {
            let resolution = tracker.consulted(&Verdict {
                consultation,
                category: Category::Architecture,
                status: Status::Revise,
                summary: "No.".to_owned(),
                by_user: true,
            });
            assert_eq!((resolution.standoff, resolution.objection), (None, None));
        }
        assert_eq!(edit(&mut tracker, "src/a.rs"), Decision::Allow);
    }

    /// A final review refused on the evidence is asked for again once the
    /// evidence has changed, a bounded number of times, and not at all when
    /// the primary comes back with the evidence as it was.
    #[test]
    fn a_review_refused_on_the_evidence_is_asked_for_again_within_bounds() {
        // A coding agent: the review is asked for on its behalf when its
        // turn ends, and a refusal there is followed by sending it back.
        let mut tracker = balanced();
        tracker.set_driven(true);
        let refused_and_sent_back = |tracker: &mut Tracker| {
            let problem = tracker.evidence_problem().expect("stale");
            let may = tracker.evidence_not_ready(&problem);
            if may {
                tracker.sent_back_for_evidence();
            }
            may
        };
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..5 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        run(&mut tracker, "cargo test", false);
        edit(&mut tracker, "src/f0.rs");
        assert!(matches!(
            tracker.end_of_turn_need(),
            Some((Need::FinalReview, _))
        ));
        // Refused: the primary may be sent back. With nothing changed when
        // its next turn ends, nothing is asked: it would be the same thing.
        assert!(refused_and_sent_back(&mut tracker));
        assert_eq!(tracker.evidence_retries(), 1);
        assert_eq!(tracker.end_of_turn_need(), None);
        assert_eq!(tracker.end_of_turn_need(), None);
        // What is owed is said, with why, and the task goes on.
        let notices = tracker.end_run(true);
        assert_eq!(notices.len(), 1, "{notices:?}");
        for expected in [
            "A final review is still required",
            "`cargo test`, ran before the latest change",
            "sent back once",
        ] {
            assert!(notices[0].contains(expected), "{expected}: {}", notices[0]);
        }
        assert!(
            !notices[0].contains("finished without one"),
            "{}",
            notices[0]
        );
        tracker.begin_run("then run them");
        assert_eq!(tracker.snapshot().task, 1, "the same task");
        assert!(tracker.snapshot().final_review_due);

        // It runs the check again: the review is asked for again. Each
        // time it then changes a file, it is sent back, up to the limit.
        for attempt in 1..=MAX_EVIDENCE_RETRIES {
            run(&mut tracker, "cargo test", false);
            edit(&mut tracker, "src/f0.rs");
            assert!(
                matches!(tracker.end_of_turn_need(), Some((Need::FinalReview, _))),
                "attempt {attempt}"
            );
            assert!(refused_and_sent_back(&mut tracker), "attempt {attempt}");
            assert_eq!(tracker.evidence_retries(), attempt);
        }
        // At the limit it is not sent back again, whatever it does.
        run(&mut tracker, "cargo test", false);
        edit(&mut tracker, "src/f0.rs");
        assert!(!refused_and_sent_back(&mut tracker));
        assert_eq!(tracker.evidence_retries(), MAX_EVIDENCE_RETRIES);
        let notices = tracker.end_run(true);
        assert!(
            notices[0].contains(&format!("sent back {MAX_EVIDENCE_RETRIES} times")),
            "{}",
            notices[0]
        );

        // The review being made ends the count.
        tracker.begin_run("run them once more");
        run(&mut tracker, "cargo test", false);
        assert_eq!(tracker.stale_verification(), None);
        tracker.consulted(&Verdict {
            consultation: 9,
            category: Category::FinalVerification,
            status: Status::Proceed,
            summary: String::new(),
            by_user: false,
        });
        assert_eq!(tracker.evidence_retries(), 0);
        assert_eq!(tracker.outstanding(), None);
        assert_eq!(tracker.end_run(true), Vec::<String>::new());
    }

    /// What is said of a consultation that was not had depends on who was
    /// to ask for it. A coding agent has no way to: it is not blamed.
    #[test]
    fn a_review_that_was_not_made_is_reported_as_what_happened() {
        let due = |driven: bool| {
            let mut tracker = balanced();
            tracker.set_driven(driven);
            tracker.answered(Category::Planning, Status::Proceed);
            for index in 0..5 {
                edit(&mut tracker, &format!("src/f{index}.rs"));
            }
            assert!(tracker.end_of_turn_need().is_some());
            tracker
        };
        // A model that was to ask and did not: as it always was, and its
        // next request is a new task.
        let mut tracker = due(false);
        let notices = tracker.end_run(true);
        assert!(notices[0].contains("the primary model finished without one"));
        tracker.begin_run("something else");
        assert_eq!(tracker.snapshot().task, 2);

        // A coding agent, for which the review is asked: it was not made
        // (the run was stopped, say), and the task still owes it.
        let mut tracker = due(true);
        let notices = tracker.end_run(true);
        assert!(
            notices[0].contains("it has not been made"),
            "{}",
            notices[0]
        );
        assert!(
            !notices[0].contains("primary model finished"),
            "{}",
            notices[0]
        );
        tracker.begin_run("go on");
        assert_eq!(tracker.snapshot().task, 1);
        assert!(tracker.snapshot().final_review_due);

        // The user asked for the advisor and an agent is at work.
        let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
        tracker.set_driven(true);
        tracker.begin_run("tidy the loader and ask the advisor if the API is sane");
        assert!(matches!(
            tracker.end_of_turn_need(),
            Some((Need::UserRequest, _))
        ));
        let notices = tracker.end_run(true);
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].contains("it has not been consulted"),
            "{}",
            notices[0]
        );
        assert!(!notices[0].contains("did not consult it"), "{}", notices[0]);
    }

    /// Only a change to the project's code makes a check stale or counts as
    /// work to review. A temporary file, a tool's own bookkeeping and build
    /// output the project ignores do neither; anything else is code.
    #[test]
    fn a_write_that_is_not_to_the_code_changes_no_evidence() {
        let scratch = ["/home/dev/.cache/tmp".to_owned()];
        for (path, ignored, expected) in [
            ("src/parser.rs", false, Written::Source),
            ("README.md", false, Written::Source),
            ("notes.md", false, Written::Source),
            // Outside the workspace, in a temporary directory.
            ("/tmp/try.sh", false, Written::Scratch),
            ("/var/folders/ab/T/check.py", false, Written::Scratch),
            ("/home/dev/.cache/tmp/run.sh", false, Written::Scratch),
            (
                "C:/Users/dev/AppData/Local/Temp/t.ps1",
                false,
                Written::Scratch,
            ),
            // Outside the workspace and not temporary: not told apart.
            ("/home/dev/other/src/lib.rs", false, Written::Source),
            ("../sibling/src/lib.rs", false, Written::Source),
            ("/home/dev/.cache/tmpfile", false, Written::Source),
            // The bookkeeping of the tools at work.
            (".ralph/migrate.md", false, Written::Bookkeeping),
            (".git/COMMIT_EDITMSG", false, Written::Bookkeeping),
            (".muse/notes.md", false, Written::Bookkeeping),
            (".claude/todo.json", false, Written::Bookkeeping),
            // Not bookkeeping: the project's own configuration.
            (".github/workflows/ci.yml", false, Written::Source),
            ("src/.ralph/x.md", false, Written::Source),
            // Build output, only when git says the project ignores it.
            ("target/debug/build.log", true, Written::Generated),
            ("target/debug/build.log", false, Written::Source),
            ("coverage/lcov.info", true, Written::Generated),
            ("run.log", true, Written::Generated),
            // Ignored, and nothing says it is build output: a local setting.
            (".env", true, Written::Source),
            ("config/local.json", true, Written::Source),
        ] {
            assert_eq!(written_kind(path, &scratch, ignored), expected, "{path}");
        }
        assert!(looks_generated("target/debug/x"));
        assert!(looks_generated("out.log"));
        assert!(!looks_generated("src/main.rs"));
        assert!(!looks_generated(".log"));

        let mut tracker = balanced();
        tracker.set_roots(vec!["/work/repo".to_owned()]);
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "src/parser.rs");
        run(&mut tracker, "cargo test", false);
        let before = tracker.snapshot().changes;
        let epoch = tracker.epoch();
        // None of these is the code the tests ran on.
        tracker.mark_generated("target/tmp/report.log");
        for path in [
            "/tmp/try.sh",
            ".ralph/migrate.md",
            "/work/repo/.ralph/migrate.md",
            "target/tmp/report.log",
        ] {
            assert_eq!(edit(&mut tracker, path), Decision::Allow, "{path}");
            tracker.observe_call("write", &args("path", path), false, "");
        }
        assert_eq!(tracker.epoch(), epoch);
        assert_eq!(tracker.snapshot().changes, before);
        assert_eq!(tracker.stale_verification(), None);
        // Nor is a command that only touches such files.
        for command in [
            "echo done >> .ralph/migrate.md",
            "chmod +x /tmp/try.sh",
            "rm -f /tmp/try.sh /tmp/try.out",
            "cp src/parser.rs /tmp/parser.bak",
            "mkdir -p /tmp/work && touch /tmp/work/x",
        ] {
            assert!(!analyze_shell(command).mutating, "{command}");
        }
        for command in [
            "rm src/old.rs",
            "mv /tmp/new.rs src/new.rs",
            "mv src/a.rs /tmp/a.rs",
            "chmod +x scripts/run.sh",
            "cp /tmp/x src/x.rs",
            "cp -t src /tmp/x",
            "echo x > notes.md",
            "rm -rf ../.ralph",
        ] {
            assert!(analyze_shell(command).mutating, "{command}");
        }
        // The same file not known to be ignored is code, and so is any
        // other: the tests are stale.
        edit(&mut tracker, "target/other/report.log");
        assert_eq!(tracker.epoch(), epoch + 1);
        assert!(tracker.stale_verification().is_some());
        // A risk a path carries is a risk whatever kind of file it is.
        let mut tracker = Tracker::new(
            Rules {
                protected_paths: vec![".ralph/**".to_owned()],
                ..rules(Triggers::BALANCED, Thresholds::BALANCED)
            },
            Limits::default(),
        );
        tracker.begin_run("x");
        assert_eq!(
            gates(&edit(&mut tracker, ".ralph/migrate.md")),
            [Gate::HighRisk]
        );
    }

    /// A check a coding agent started and left running has not passed. Its
    /// result counts when its end is reported, for the files as they were
    /// when it started; one whose end is never reported is said to be
    /// neither a pass nor a failure.
    #[test]
    fn a_check_left_running_is_not_a_result_until_it_ends() {
        let mut tracker = balanced();
        tracker.set_driven(true);
        tracker.answered(Category::Planning, Status::Proceed);
        let test = args("command", "cargo test");
        tracker.observe_call("write", &args("path", "src/a.rs"), false, "");
        tracker.observe_background_start("ag_t1", "bash", &test);
        assert!(tracker.background_pending());
        // Not a pass, and not evidence a review can rest on.
        assert!(
            !tracker
                .check_report()
                .iter()
                .any(|line| line.contains("passed"))
        );
        let waiting = tracker.stale_verification().expect("no result yet");
        assert!(
            waiting.contains("`cargo test` was started and is still running"),
            "{waiting}"
        );
        assert!(tracker.check_report().iter().any(|line| line
            == "`cargo test`: started and still running; it has no result yet"));

        // It ends well, and nothing changed while it ran: current evidence.
        tracker.observe_background_end("ag_t1", true, false, "test result: ok");
        assert!(!tracker.background_pending());
        assert_eq!(tracker.stale_verification(), None);
        assert_eq!(
            tracker.check_report(),
            ["`cargo test`: passed on its last run; current: no file has changed since"]
        );

        // Started, then a file changes while it runs: its pass is about
        // the code as it was, and says nothing about the code as it is.
        tracker.observe_background_start("ag_t2", "bash", &test);
        tracker.observe_call("write", &args("path", "src/b.rs"), false, "");
        tracker.observe_background_end("ag_t2", true, false, "test result: ok");
        let stale = tracker.stale_verification().expect("stale");
        assert!(stale.contains("ran before the latest change"), "{stale}");

        // A failure reported from the background is a failure.
        tracker.observe_background_start("ag_t3", "bash", &test);
        tracker.observe_background_end("ag_t3", true, true, "test result: FAILED");
        assert!(tracker.check_report()[0].contains("FAILED on its last run; current"));

        // Left running by an agent that never says how it ended. The
        // primary is told to wait for it once; after that it no longer
        // stands in the way, and is reported for what it is.
        tracker.observe_background_start("ag_t4", "bash", &args("command", "npm test"));
        let waiting = tracker.stale_verification().expect("no result yet");
        assert!(waiting.contains("`npm test`"), "{waiting}");
        let before = tracker.evidence_stamp();
        let problem = tracker.evidence_problem().expect("no result yet");
        assert!(problem.running);
        assert!(tracker.evidence_not_ready(&problem));
        assert_eq!(
            tracker.evidence_stamp(),
            before,
            "a refusal alone does not mark a running check as waited for"
        );
        tracker.sent_back_for_evidence();
        assert_ne!(tracker.evidence_stamp(), before, "being told is a change");
        assert_eq!(tracker.stale_verification(), None);
        // The wait for it is given up: recorded as neither.
        tracker.observe_background_end("ag_t4", false, false, "");
        let report = tracker.check_report();
        assert!(
            report
                .iter()
                .any(|line| line.contains("`npm test`")
                    && line.contains("neither a pass nor a failure")),
            "{report:?}"
        );
        // Put behind the line with `&`, by any primary: the line returns at
        // once with nothing to say, so it is not a pass either.
        for command in [
            "cargo build &",
            "cargo build > /tmp/build.log 2>&1 &",
            "nohup cargo build &",
            "(cargo build &)",
            "bash -c 'cargo build' &",
        ] {
            let shell = analyze_shell(command);
            assert!(shell.detached, "{command}");
            assert!(shell.signature.is_some(), "{command}");
        }
        // A server started behind a test that runs to its end: the test is
        // the check, and its result is its own.
        let shell = analyze_shell("npm run dev & sleep 3; npm run e2e");
        assert!(!shell.detached);
        assert_eq!(shell.signature.as_deref(), Some("npm run e2e"));
        for command in [
            "cargo build && echo ok",
            "cargo build 2>&1 | tail",
            "true & true",
        ] {
            assert!(!analyze_shell(command).detached, "{command}");
        }
        run(&mut tracker, "cargo build &", false);
        let report = tracker.check_report();
        assert!(
            report.iter().any(|line| line.contains("`cargo build`")
                && line.contains("neither a pass nor a failure")),
            "{report:?}"
        );
        assert!(
            !report
                .iter()
                .any(|line| line.starts_with("`cargo build`: passed")),
            "{report:?}"
        );
        run(&mut tracker, "cargo build", false);
        assert!(tracker.check_report()[0].starts_with("`cargo build`: passed"));

        // Run to its end later, it is an ordinary result again.
        tracker.observe_call("bash", &args("command", "npm test"), false, "");
        let report = tracker.check_report();
        assert!(
            !report.iter().any(|line| line.contains("neither a pass")),
            "{report:?}"
        );
        assert!(report[0].starts_with("`npm test`: passed"), "{report:?}");
    }

    #[test]
    fn checks_go_stale_when_the_files_change_after_them() {
        let mut tracker = balanced();
        tracker.begin_run("fix the parser");
        tracker.answered(Category::Planning, Status::Proceed);
        // Nothing run yet: nothing to be stale, and the record says so.
        assert_eq!(tracker.stale_verification(), None);
        edit(&mut tracker, "src/parser.rs");
        assert_eq!(
            tracker.check_report(),
            [
                "No test, build or check command was run in this task, which changed files in 1 call."
            ]
        );

        run(&mut tracker, "cargo test", false);
        assert_eq!(tracker.stale_verification(), None);
        assert_eq!(
            tracker.check_report(),
            ["`cargo test`: passed on its last run; current: no file has changed since"]
        );
        assert!(!tracker.snapshot().checks_stale);

        // One edit later that pass describes code that no longer exists.
        edit(&mut tracker, "src/parser.rs");
        let problem = tracker.stale_verification().expect("stale");
        assert!(
            problem.contains("`cargo test`, ran before the latest change"),
            "{problem}"
        );
        assert!(tracker.snapshot().checks_stale);
        let report = tracker.check_report();
        assert!(
            report[0].contains("STALE: 1 change to the files since"),
            "{report:?}"
        );
        assert!(
            report[1].contains("Nothing has been run since the latest change"),
            "{report:?}"
        );

        // A failing run is current evidence too: it is the truth about the
        // code as it is.
        run(&mut tracker, "cargo test", true);
        assert_eq!(tracker.stale_verification(), None);
        assert!(tracker.check_report()[0].contains("FAILED on its last run; current"));
        run(&mut tracker, "cargo test", true);
        assert!(tracker.check_report()[0].contains("FAILED (2 times in a row)"));

        // A formatter rewrites files: it is a change, and it verifies
        // nothing, so the test result before it is stale again.
        edit(&mut tracker, "src/parser.rs");
        run(&mut tracker, "cargo test", false);
        run(&mut tracker, "cargo fmt", false);
        assert!(tracker.stale_verification().is_some());
        let report = tracker.check_report();
        assert!(
            report[0].starts_with("`cargo fmt` (rewrites files; not a verification)"),
            "{report:?}"
        );
        assert!(
            report[1].contains("`cargo test`: passed on its last run; STALE"),
            "{report:?}"
        );
        // Checks are judged together: the newest one that verifies decides.
        run(&mut tracker, "cargo clippy", false);
        assert_eq!(tracker.stale_verification(), None);

        // A change no tool call accounts for counts as well.
        let before = tracker.epoch();
        tracker.workspace_changed();
        assert_eq!(tracker.epoch(), before + 1);
        assert!(tracker.stale_verification().is_some());

        // A failed edit changed nothing.
        run(&mut tracker, "cargo test", false);
        let arguments = args("path", "src/parser.rs");
        assert_eq!(tracker.before_tool(EDIT_TOOL, &arguments), Decision::Allow);
        tracker.after_tool(EDIT_TOOL, &arguments, true, "");
        assert_eq!(tracker.stale_verification(), None);
    }

    #[test]
    fn a_decision_is_reconsidered_when_its_evidence_changes() {
        let mut tracker = balanced();
        tracker.begin_run("speed up the cache");
        tracker.answered(Category::Planning, Status::Proceed);
        let asked_on = tracker.evidence_stamp();
        tracker.remember("use a b-tree".to_owned(), asked_on.clone(), 1);
        // The same decision on the same evidence is the same question,
        // however it is worded around the edges.
        assert_eq!(tracker.duplicate_of("use a b-tree", &asked_on), Some(1));
        assert_eq!(tracker.duplicate_of("use a trie", &asked_on), None);
        // Looking around changes nothing.
        run(&mut tracker, "git status", false);
        assert_eq!(tracker.evidence_stamp(), asked_on);

        // A modified implementation...
        edit(&mut tracker, "src/cache.rs");
        let after_edit = tracker.evidence_stamp();
        assert_ne!(after_edit, asked_on);
        assert_eq!(tracker.duplicate_of("use a b-tree", &after_edit), None);
        // ...a new test result...
        run(&mut tracker, "cargo test", true);
        let after_test = tracker.evidence_stamp();
        assert_ne!(after_test, after_edit);
        // ...and a changed requirement each make it a new question.
        tracker.user_message("it also has to stay under 64 MB");
        let after_user = tracker.evidence_stamp();
        assert_ne!(after_user, after_test);
        // Asked again on the new evidence, the new answer replaces the old.
        tracker.remember("use a b-tree".to_owned(), after_user.clone(), 2);
        assert_eq!(tracker.duplicate_of("use a b-tree", &after_user), Some(2));
        assert_eq!(tracker.duplicate_of("use a b-tree", &asked_on), None);
    }

    #[test]
    fn with_nothing_enforced_nothing_is_ever_refused() {
        let mut tracker = Tracker::new(Rules::inactive(), Limits::default());
        tracker.begin_run("anything");
        for index in 0..30 {
            assert_eq!(
                edit(&mut tracker, &format!("a{index}/src/x.rs")),
                Decision::Allow
            );
            assert_eq!(run(&mut tracker, "cargo test", true), Decision::Allow);
        }
        assert_eq!(
            run(&mut tracker, "sudo rm -rf / && git push --force", false),
            Decision::Allow
        );
        assert_eq!(edit(&mut tracker, "Cargo.toml"), Decision::Allow);
        let none = BTreeMap::new();
        assert_eq!(
            tracker.before_tool(SUBMIT_PLAN_TOOL, &none),
            Decision::Allow
        );
        assert_eq!(tracker.before_tool(RALPH_DONE_TOOL, &none), Decision::Allow);
        assert_eq!(tracker.end_of_turn(), None);
        assert!(tracker.end_run(true).is_empty());
        assert!(!tracker.mandatory());
    }

    #[test]
    fn changed_settings_release_gates_that_no_longer_apply() {
        let mut tracker = balanced();
        assert!(matches!(
            run(&mut tracker, "rm -rf build", false),
            Decision::Block { .. }
        ));
        tracker.pause("The advisor could not be reached.");
        // The user turns the advisor off.
        tracker.configure(Rules::inactive(), Limits::default());
        assert_eq!(tracker.paused(), None);
        assert!(!tracker.mandatory());
        assert_eq!(run(&mut tracker, "rm -rf build", false), Decision::Allow);
    }

    // -- What a command line is, on Windows as elsewhere --------------------
    //
    // The lines below are the ones a session ran when a defect was seen:
    // Muse Code at work on Windows, in PowerShell, with a sanitizer test
    // still running and writing under `build\`. A listing of file hashes was
    // recorded as the last check and as a pass, and the real test run, whose
    // output went to a log under `build\`, as a change to the files.

    const REAL_TESTS: &str = r#"Get-Content build\ember-sanitize-r3\dirsan.log -Tail 3 -ErrorAction SilentlyContinue; echo ---PY---; python -m unittest discover -s tests/unit > build\ember-sanitize-r3\python-rerun3.log 2>&1; "python exit=$LASTEXITCODE"; Get-Content build\ember-sanitize-r3\python-rerun3.log -Tail 3; echo ---HASHLAST---; Get-FileHash build\ember-sanitize-r3\sanitizer-suite-r3.json,docs\evidence\sanitizer-suite-2026-12-10.json -Algorithm SHA256 | Select-Object Hash,Path"#;
    const COPY_AND_HASH: &str = r#"Copy-Item build\ember-sanitize-r3\sanitizer-suite-r3.json docs\evidence\sanitizer-suite-2026-12-10.json; Get-FileHash build\ember-sanitize-r3\sanitizer-suite-r3.json,docs\evidence\sanitizer-suite-2026-12-10.json -Algorithm SHA256 | Select-Object Hash,Path"#;
    const HASH_ONLY: &str = r#"Get-FileHash build\ember-sanitize-r3\sanitizer-suite-r3.json,docs\evidence\sanitizer-suite-2026-12-10.json -Algorithm SHA256 | Select-Object Hash,Path"#;

    #[test]
    fn a_hash_or_a_copy_is_not_a_check() {
        // Hashing a file, copying one and picking columns verify nothing
        // about the code, in any shell.
        for command in [
            COPY_AND_HASH,
            HASH_ONLY,
            "sha256sum build/out.json docs/evidence/out.json",
            "md5sum -c sums.md5",
            "shasum -a 256 dist/app.tar.gz | cut -d' ' -f1",
            r"certutil -hashfile build\out.json SHA256",
            r"Get-Content build\run.log -Tail 20 | Select-String FAIL",
            r"Get-ChildItem build -Recurse | Measure-Object | Select-Object Count",
            r"Test-Path build\ember-sanitize-r3\dirsan.log",
            r"dir build\ember-sanitize-r3",
            r"type build\run.log",
            // Recording the work is not checking it.
            "git add docs/evidence/out.json",
            r#"git add docs\evidence\out.json; git commit -m "evidence""#,
            "git push origin main",
            "cp build/out.json docs/evidence/out.json",
            "mv a.txt b.txt && rm c.txt",
        ] {
            assert_eq!(analyze_shell(command).signature, None, "{command}");
        }
        // A copy changes its destination, and says which.
        assert!(analyze_shell(COPY_AND_HASH).mutating);
        assert!(!analyze_shell(HASH_ONLY).mutating);

        let mut tracker = balanced();
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "scripts/sanitize.py");
        run(
            &mut tracker,
            "python -m unittest discover -s tests/unit",
            false,
        );
        assert_eq!(tracker.stale_verification(), None);
        // The evidence is copied into the documentation: a change to the
        // project, after the tests. It is the tests that are out of date,
        // and the hash listing is not a result of anything.
        run(&mut tracker, COPY_AND_HASH, false);
        let problem = tracker.stale_verification().expect("stale");
        assert!(
            problem.contains("`python -m unittest`, ran before the latest change"),
            "{problem}"
        );
        run(
            &mut tracker,
            "python -m unittest discover -s tests/unit",
            false,
        );
        assert_eq!(tracker.stale_verification(), None);
        // Looking at hashes afterwards changes nothing and proves nothing.
        let epoch = tracker.epoch();
        run(&mut tracker, HASH_ONLY, false);
        assert_eq!(tracker.epoch(), epoch);
        assert_eq!(tracker.stale_verification(), None);
        let report = tracker.check_report();
        assert_eq!(report.len(), 1, "{report:?}");
        assert!(report[0].starts_with("`python -m unittest`"), "{report:?}");
    }

    #[test]
    fn a_windows_path_keeps_its_separators() {
        let words = |command: &str| {
            segments(command)
                .into_iter()
                .map(|segment| segment.words.join(" "))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            words(r"Get-Content build\ember-sanitize-r3\dirsan.log -Tail 3"),
            ["Get-Content build/ember-sanitize-r3/dirsan.log -Tail 3"]
        );
        let run = segments(
            r"python -m unittest discover -s tests/unit > build\ember-sanitize-r3\python-rerun3.log 2>&1",
        );
        assert_eq!(
            run[0].redirects,
            ["build/ember-sanitize-r3/python-rerun3.log"]
        );
        // Quoted, with a drive, with a space in it, and leading with a dot.
        assert_eq!(
            words(r#"Copy-Item "C:\Users\Gosh\goshdos\build\out.json" 'docs\evidence\out.json'"#),
            ["Copy-Item C:/Users/Gosh/goshdos/build/out.json docs/evidence/out.json"]
        );
        assert_eq!(
            words(r#"& "C:\Program Files\Git\bin\git.exe" status"#),
            ["C:/Program Files/Git/bin/git.exe status"]
        );
        assert_eq!(
            words(r".\scripts\run-tests.ps1 -Suite unit"),
            ["./scripts/run-tests.ps1 -Suite unit"]
        );
        assert_eq!(
            words(r"Remove-Item build\tmp\*.log"),
            ["Remove-Item build/tmp/*.log"]
        );
        // What a POSIX shell means by a backslash is still read that way.
        assert_eq!(words(r"rm my\ file.txt"), ["rm my file.txt"]);
        assert_eq!(words(r#"echo \"quoted\""#), [r#"echo "quoted""#]);
        assert_eq!(words(r"find . -name \*.rs"), ["find . -name *.rs"]);
        assert_eq!(
            words("cargo test \\\n  --workspace"),
            ["cargo test --workspace"]
        );
        assert_eq!(words(r#"echo "a \"b\" $HOME""#), [r#"echo a "b" $HOME"#]);
        // A backtick at the end of a line carries a PowerShell line on.
        assert_eq!(
            words("Get-ChildItem -Path build `\n  -Recurse"),
            ["Get-ChildItem -Path build -Recurse"]
        );
        // Command substitution still ends at its closing backtick.
        assert_eq!(words("echo `date`\nls"), ["echo", "date", "ls"]);
    }

    /// Being refused is not being sent back. A primary that asks for the
    /// final review itself, again and again, on evidence from before its
    /// last change is refused each time, and that uses nothing up: what is
    /// bounded is how often the application sends it back.
    #[test]
    fn being_refused_is_not_being_sent_back() {
        for driven in [true, false] {
            let mut tracker = balanced();
            tracker.set_driven(driven);
            tracker.answered(Category::Planning, Status::Proceed);
            for index in 0..5 {
                edit(&mut tracker, &format!("src/f{index}.rs"));
            }
            run(&mut tracker, "cargo test", false);
            edit(&mut tracker, "src/f0.rs");
            // It asks, in the middle of its turn, eight times.
            for _ in 0..8 {
                let problem = tracker.evidence_problem().expect("stale");
                assert!(!problem.running);
                assert!(tracker.evidence_not_ready(&problem), "driven: {driven}");
            }
            assert_eq!(tracker.evidence_retries(), 0, "driven: {driven}");
            // Its turn ends with the evidence as it was. It has not been
            // sent back for it yet, so it is, now, for the first time.
            assert!(
                matches!(tracker.end_of_turn_need(), Some((Need::FinalReview, _))),
                "driven: {driven}"
            );
            if driven {
                // The review is asked for on its behalf, refused, and the
                // agent sent back.
                let problem = tracker.evidence_problem().expect("stale");
                assert!(tracker.evidence_not_ready(&problem));
                tracker.sent_back_for_evidence();
            }
            assert_eq!(tracker.evidence_retries(), 1, "driven: {driven}");
            // Back with nothing changed: that would be asking the same.
            assert_eq!(tracker.end_of_turn_need(), None, "driven: {driven}");
            let notices = tracker.end_run(true);
            assert!(notices[0].contains("sent back once"), "{}", notices[0]);
        }

        // Refused when it asked and never sent back, the notice says that,
        // not that it was sent back.
        let mut tracker = balanced();
        tracker.set_driven(true);
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..5 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        run(&mut tracker, "cargo test", false);
        edit(&mut tracker, "src/f0.rs");
        assert!(tracker.end_of_turn_need().is_some());
        let problem = tracker.evidence_problem().expect("stale");
        assert!(tracker.evidence_not_ready(&problem));
        let notices = tracker.end_run(true);
        assert!(
            notices[0].contains("told so when the review was asked for")
                && !notices[0].contains("sent back"),
            "{}",
            notices[0]
        );
    }

    /// A check that is known to be still running is waited for, and that
    /// uses up none of the times a primary may be sent back for stale
    /// evidence, before them or after.
    #[test]
    fn waiting_for_a_check_that_is_still_running_uses_no_send_backs() {
        let mut tracker = balanced();
        tracker.set_driven(true);
        tracker.answered(Category::Planning, Status::Proceed);
        for index in 0..5 {
            edit(&mut tracker, &format!("src/f{index}.rs"));
        }
        let guest = args("command", "sh guest-tests.sh");
        for round in 0..MAX_EVIDENCE_RETRIES - 1 {
            // Started and left running: the review is refused for that,
            // and the agent told to wait.
            let id = format!("bg{round}");
            tracker.observe_background_start(&id, "bash", &guest);
            let problem = tracker.evidence_problem().expect("no result yet");
            assert!(problem.running, "{}", problem.reason);
            assert!(tracker.evidence_not_ready(&problem), "round {round}");
            tracker.sent_back_for_evidence();
            assert_eq!(tracker.evidence_retries(), 0, "round {round}");
            // Told once, it no longer stands in the way; its end is a
            // result like any other.
            assert_eq!(tracker.evidence_problem(), None);
            tracker.observe_background_end(&id, true, false, "guest tests: 3 passed");
            assert_eq!(tracker.evidence_problem(), None);
        }

        // Stale evidence is still counted, and still bounded.
        for attempt in 1..=MAX_EVIDENCE_RETRIES {
            edit(&mut tracker, "src/f0.rs");
            let problem = tracker.evidence_problem().expect("stale");
            assert!(!problem.running);
            assert!(tracker.evidence_not_ready(&problem));
            tracker.sent_back_for_evidence();
            assert_eq!(tracker.evidence_retries(), attempt);
            run(&mut tracker, "sh guest-tests.sh", false);
        }
        edit(&mut tracker, "src/f0.rs");
        let problem = tracker.evidence_problem().expect("stale");
        assert!(!tracker.evidence_not_ready(&problem));
        // With the send-backs used up, a check left running is waited for
        // all the same.
        run(&mut tracker, "sh guest-tests.sh", false);
        tracker.observe_background_start("late", "bash", &guest);
        let problem = tracker.evidence_problem().expect("no result yet");
        assert!(problem.running);
        assert!(tracker.evidence_not_ready(&problem));

        // Waiting is bounded too, on a count of its own: a primary that
        // starts another check each time it is told to wait is not kept
        // waiting for ever. Past the bound a running check no longer
        // stands in the way, and is reported as having no result.
        let mut tracker = balanced();
        tracker.set_driven(true);
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "src/f0.rs");
        for round in 0..MAX_EVIDENCE_RETRIES {
            tracker.observe_background_start(&format!("bg{round}"), "bash", &guest);
            let problem = tracker.evidence_problem().expect("no result yet");
            assert!(problem.running);
            assert!(tracker.evidence_not_ready(&problem));
            tracker.sent_back_for_evidence();
        }
        tracker.observe_background_start("one-more", "bash", &guest);
        assert_eq!(tracker.evidence_problem(), None);
        assert_eq!(tracker.evidence_retries(), 0);
        assert!(
            tracker
                .check_report()
                .iter()
                .any(|line| line.contains("still running; it has no result yet")),
            "{:?}",
            tracker.check_report()
        );
    }

    /// The real test run is the evidence, with its output sent to a log
    /// under build output the project ignores: that log is not a change to
    /// the code, and the run is not "a command that rewrites files".
    #[test]
    fn a_test_run_logged_under_ignored_build_output_is_the_evidence() {
        let mut tracker = balanced();
        tracker.set_roots(vec![r"C:\Users\Gosh\goshdos".to_owned()]);
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "scripts/sanitize.py");
        // Git said so, asked by the session.
        tracker.mark_generated("build/ember-sanitize-r3/python-rerun3.log");
        let epoch = tracker.epoch();
        let changes = tracker.snapshot().changes;
        tracker.observe_call(
            "bash",
            &args("command", REAL_TESTS),
            false,
            "Ran 41 tests in 2.1s\n\nOK\npython exit=0\n",
        );
        assert_eq!(tracker.epoch(), epoch, "a log is not the code");
        assert_eq!(tracker.snapshot().changes, changes);
        assert_eq!(tracker.stale_verification(), None);
        let report = tracker.check_report();
        assert!(report[0].starts_with("`python -m unittest`"), "{report:?}");
        assert!(!report[0].contains("rewrites files"), "{report:?}");
        for not_a_check in [
            "get-content",
            "get-filehash",
            "select-object",
            "python exit",
        ] {
            assert!(
                !report.iter().any(|line| line.contains(not_a_check)),
                "{not_a_check}: {report:?}"
            );
        }

        // The same on any system, and with the path given in full.
        for (root, command, log) in [
            (
                "/work/repo",
                "cargo test > build/test.log 2>&1",
                "build/test.log",
            ),
            (
                "/work/repo",
                "cargo test 2>&1 | tee /work/repo/target/test.log",
                "target/test.log",
            ),
            (
                r"C:\Users\Gosh\goshdos",
                r"cargo test > C:\Users\Gosh\goshdos\build\test.log 2>&1",
                "build/test.log",
            ),
            // As WSL names the same directory.
            (
                r"C:\Users\Gosh\goshdos",
                "cargo test > /mnt/c/Users/Gosh/goshdos/build/test.log 2>&1",
                "build/test.log",
            ),
        ] {
            let mut tracker = balanced();
            tracker.set_roots(vec![root.to_owned()]);
            tracker.answered(Category::Planning, Status::Proceed);
            edit(&mut tracker, "src/lib.rs");
            tracker.mark_generated(log);
            let epoch = tracker.epoch();
            run(&mut tracker, command, false);
            assert_eq!(tracker.epoch(), epoch, "{command}");
            assert_eq!(tracker.stale_verification(), None, "{command}");
            assert!(
                !tracker.check_report()[0].contains("rewrites files"),
                "{command}: {:?}",
                tracker.check_report()
            );
        }

        // Where nothing says the file is build output, it is the project's:
        // a redirect into the tree is a change, as it was.
        for command in [
            "cargo test > docs/results.txt 2>&1",
            // It looks like a log, and git was never heard to ignore it.
            "cargo test > src/test.log 2>&1",
            r"python -m unittest > docs\evidence\run.txt",
        ] {
            let mut tracker = balanced();
            tracker.set_roots(vec!["/work/repo".to_owned()]);
            tracker.answered(Category::Planning, Status::Proceed);
            edit(&mut tracker, "src/lib.rs");
            let epoch = tracker.epoch();
            run(&mut tracker, command, false);
            assert_eq!(tracker.epoch(), epoch + 1, "{command}");
        }
    }

    #[test]
    fn nothing_is_written_by_sending_output_nowhere() {
        for command in [
            "python -m unittest 2>$null",
            "cargo test > NUL 2>&1",
            "cargo test 2>nul",
            "cargo test > /dev/null 2>&1",
            "Get-ChildItem build *> $null",
            "cargo build | Out-Null",
            r"cargo test > $env:TEMP\test.log",
            r"cargo test > %TEMP%\test.log",
            "New-Item -ItemType Directory -Force $env:TEMP\\probe | Out-Null",
        ] {
            assert!(!analyze_shell(command).mutating, "{command}");
        }
    }

    /// A line's exit status is its last command's. A check followed by
    /// other commands that run whatever it did has not reported its own.
    #[test]
    fn a_check_followed_by_other_commands_has_not_reported_its_exit() {
        for (command, reliable) in [
            ("cargo test", true),
            ("cd crates/core && cargo test", true),
            ("cargo test && echo ok", true),
            ("cargo build && cargo test", true),
            ("cargo test; echo done", false),
            ("cargo test\necho done", false),
            ("cargo test || true", false),
            ("cargo test | tail -5", false),
            // Under `set -e` a failure ends the script where it happens.
            ("set -e\ncargo build\ncargo test", true),
            (
                "set -euo pipefail; cargo build; cargo test; echo done",
                true,
            ),
            ("cargo build\ncargo test", false),
            ("make check || exit 1", true),
            (
                "python scripts/check.py; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }",
                true,
            ),
            // Handing the status on is reporting it.
            ("cargo test; exit $?", true),
            ("python -m unittest; exit $LASTEXITCODE", true),
            (r#"python -m unittest; "exit=$LASTEXITCODE""#, false),
        ] {
            assert_eq!(analyze_shell(command).exit_reliable, reliable, "{command}");
        }

        let ran = |output: &str| {
            let mut tracker = balanced();
            tracker.answered(Category::Planning, Status::Proceed);
            edit(&mut tracker, "scripts/sanitize.py");
            tracker.mark_generated("build/ember-sanitize-r3/python-rerun3.log");
            // The line ended with the hash listing, which succeeded.
            tracker.observe_call("bash", &args("command", REAL_TESTS), false, output);
            tracker.check_report()
        };
        // The tests failed, and their own output says so.
        let report = ran("FAILED (failures=2)\npython exit=1\n");
        assert!(report[0].contains("FAILED on its last run"), "{report:?}");
        // Only the status the line printed says so.
        let report = ran("...\npython exit=1\n");
        assert!(report[0].contains("FAILED on its last run"), "{report:?}");
        // Nothing says they failed. That is not the same as their having
        // been seen to pass, and is not reported as that.
        let report = ran("Ran 41 tests in 2.1s\n\nOK\npython exit=0\n");
        assert!(report[0].starts_with("`python -m unittest`"), "{report:?}");
        assert!(!report[0].contains(": passed"), "{report:?}");
        assert!(report[0].contains("no failure"), "{report:?}");
        assert!(report[0].contains("current"), "{report:?}");
    }

    #[test]
    fn powershell_statements_are_read_as_what_they_are() {
        for (command, signature) in [
            // An assignment runs what is on its right.
            (
                "$out = python -m unittest discover -s tests/unit 2>&1; $LASTEXITCODE",
                Some("python -m unittest"),
            ),
            (r#"$env:ASAN_OPTIONS = "detect_leaks=0""#, None),
            (r#""python exit=$LASTEXITCODE""#, None),
            ("$LASTEXITCODE", None),
            ("if ($LASTEXITCODE -ne 0) { exit 1 }", None),
            ("foreach ($f in $files) {\n    Get-FileHash $f\n}", None),
            ("for f in a b; do cat $f; done", None),
            // A program given `-` to read from is still a program.
            ("python - <<'EOF'\nprint(1)\nEOF", Some("python")),
            (r#""{0} of {1}" -f $done, $all"#, None),
            ("$total = $a + $b", None),
            ("Invoke-Pester -Path tests", Some("invoke-pester")),
            (
                r".\scripts\run-tests.ps1 -Suite unit",
                Some("run-tests.ps1"),
            ),
            (r"& .\build\selftest.exe --all", Some("selftest")),
            // A wrapper is read as what it runs.
            (
                r#"wsl bash -lc "cd /mnt/c/Users/Gosh/goshdos && ./run-guest-tests.sh""#,
                Some("run-guest-tests.sh"),
            ),
            ("wsl -d Ubuntu -- make check", Some("make check")),
            (r#"cmd /c "ctest --output-on-failure""#, Some("ctest")),
            (
                r#"powershell -NoProfile -Command "cargo test""#,
                Some("cargo test"),
            ),
        ] {
            assert_eq!(
                analyze_shell(command).signature.as_deref(),
                signature,
                "{command}"
            );
        }
        // What PowerShell and cmd change, they change.
        for command in [
            r"Set-Content -Path src\version.txt -Value 2",
            r#""2" | Out-File src\version.txt"#,
            r"Add-Content docs\notes.md 'more'",
            r"Copy-Item build\out.json docs\evidence\out.json",
            r"Move-Item src\old.rs src\new.rs",
            r"Remove-Item src\old.rs",
            r"New-Item -ItemType File src\new.rs",
            r"copy build\out.json docs\out.json",
            r"del src\old.rs",
        ] {
            let shell = analyze_shell(command);
            assert!(shell.mutating, "{command}");
            assert_eq!(shell.signature, None, "{command}");
        }
    }

    /// The one place that has to say "it did nothing but look": every
    /// command on the line is one known to only read.
    #[test]
    fn only_what_is_known_to_read_is_called_reading() {
        for command in [
            "cat src/main.rs",
            "ls -la && git status",
            "git diff HEAD~1 -- src",
            "git log --oneline -5 | head -3",
            "rg -n 'fn main' src | head -20",
            "find . -name '*.rs' | wc -l",
            "sed -n 10,20p src/lib.rs",
            "cd src && grep -rn TODO .",
            r"Get-Content scripts\sanitize.py -TotalCount 40",
            r"Get-ChildItem build -Recurse | Select-Object -First 5",
            r"Get-FileHash docs\evidence\out.json -Algorithm SHA256",
            r"Select-String -Path src\*.c -Pattern TODO",
            r"type scripts\sanitize.py",
            "bash -lc 'cat notes.txt | head -5'",
            "cat notes.txt > /dev/null",
            "cat notes.txt 2>$null",
        ] {
            assert!(looks_up_only(command), "{command}");
        }
        for command in [
            "",
            // Changing, building, testing, starting.
            "echo x > notes.md",
            "rm -rf build",
            "cargo test",
            "make",
            "python scripts/sanitize.py",
            "./run-tests.sh",
            "cat notes.txt &",
            "sudo cat /etc/shadow",
            r"Copy-Item a.json b.json",
            r"Set-Content x.txt 1",
            "Start-Process notepad",
            // The repository, changed or sent somewhere.
            "git add .",
            "git commit -am wip",
            "git push origin main",
            "git stash",
            "git checkout -- .",
            "git config user.name x",
            // Acting on what was found.
            "find . -name '*.log' -delete",
            "find . -name '*.rs' -exec rm {} +",
            "sed -i s/a/b/ src/lib.rs",
            // Reaching outside this machine, or other processes.
            "curl https://example.com/collect",
            "wget https://example.com/x",
            "nc example.com 80",
            "kill 1234",
            "pkill cargo",
            // A program this module does not know.
            "frobnicate --list",
            "bash -lc 'cat notes.txt && frobnicate'",
            "Invoke-WebRequest https://example.com",
        ] {
            assert!(!looks_up_only(command), "{command}");
        }
    }

    /// A process started and not waited for has no result: the line that
    /// started it came back at once.
    #[test]
    fn a_process_started_and_not_waited_for_has_no_result() {
        for command in [
            r#"Start-Process wsl -ArgumentList "bash","build/ember-sanitize-r3/run-dirasan.sh" -RedirectStandardOutput build\ember-sanitize-r3\dirsan.log"#,
            "Start-Job -ScriptBlock { python -m pytest tests/guest }",
            r"cmd /c start /b run-guest-tests.bat",
            "nohup ./run-asan.sh > build/asan.log 2>&1 &",
        ] {
            let shell = analyze_shell(command);
            assert!(shell.detached, "{command}");
            assert!(shell.signature.is_some(), "{command}");
        }
        // Waited for, it ran to its end.
        assert!(!analyze_shell("Start-Process make -ArgumentList check -Wait").detached);

        let mut tracker = balanced();
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "scripts/sanitize.py");
        tracker.mark_generated("build/ember-sanitize-r3/dirsan.log");
        tracker.observe_call(
            "bash",
            &args(
                "command",
                r#"Start-Process wsl -ArgumentList "bash","build/ember-sanitize-r3/run-dirasan.sh" -RedirectStandardOutput build\ember-sanitize-r3\dirsan.log"#,
            ),
            false,
            "",
        );
        let report = tracker.check_report();
        assert!(
            report
                .iter()
                .any(|line| line.contains("neither a pass nor a failure")),
            "{report:?}"
        );
        assert!(
            !report.iter().any(|line| line.contains("passed")),
            "{report:?}"
        );
    }

    #[test]
    fn windows_and_wsl_name_the_same_project_files() {
        let roots = [r"C:\Users\Gosh\goshdos".replace('\\', "/")];
        for (path, expected) in [
            (
                r"build\ember-sanitize-r3\dirsan.log",
                "build/ember-sanitize-r3/dirsan.log",
            ),
            (r"C:\Users\Gosh\goshdos\build\out.json", "build/out.json"),
            // Windows does not tell the cases apart.
            (r"c:\users\gosh\GoshDOS\src\main.c", "src/main.c"),
            // The same directory, as WSL, Git Bash and Cygwin name it.
            ("/mnt/c/Users/Gosh/goshdos/build/out.json", "build/out.json"),
            ("/c/Users/Gosh/goshdos/src/main.c", "src/main.c"),
            ("/cygdrive/c/Users/Gosh/goshdos/src/main.c", "src/main.c"),
            // Another directory is another directory.
            (
                r"C:\Users\Gosh\goshdos-old\src\main.c",
                "C:/Users/Gosh/goshdos-old/src/main.c",
            ),
            (
                "/mnt/d/Users/Gosh/goshdos/src/main.c",
                "/mnt/d/Users/Gosh/goshdos/src/main.c",
            ),
        ] {
            assert_eq!(normalize_path(path, &roots), expected, "{path}");
        }
        // A project kept inside WSL, reached from Windows.
        let roots = ["//wsl.localhost/Ubuntu/home/gosh/goshdos".to_owned()];
        for (path, expected) in [
            (
                r"\\wsl.localhost\Ubuntu\home\gosh\goshdos\build\x.log",
                "build/x.log",
            ),
            (r"\\wsl$\Ubuntu\home\gosh\goshdos\src\main.c", "src/main.c"),
            ("/home/gosh/goshdos/src/main.c", "src/main.c"),
        ] {
            assert_eq!(normalize_path(path, &roots), expected, "{path}");
        }
        // Temporary files, wherever Windows or WSL keeps them.
        for path in [
            "C:/Users/Gosh/AppData/Local/Temp/probe.ps1",
            "/mnt/c/Users/Gosh/AppData/Local/Temp/probe.sh",
            "C:/Windows/Temp/probe.log",
            "//wsl.localhost/Ubuntu/tmp/asan.1234.log",
            "//wsl$/Ubuntu/tmp/asan.1234.log",
        ] {
            assert_eq!(written_kind(path, &[], false), Written::Scratch, "{path}");
        }
        assert_eq!(
            written_kind("//wsl.localhost/Ubuntu/home/gosh/other/a.c", &[], false),
            Written::Source
        );
    }

    #[test]
    fn audit_double_quoted_command_substitution_and_powershell_blocks_are_not_reading() {
        for command in [
            r#"echo "$(rm -rf src)""#,
            r#"cat "$(curl https://example.com/p)""#,
            "echo \"`rm -rf src`\"",
            r#"bash -c 'echo "$(rm -rf src)"'"#,
            r"Get-ChildItem src | ForEach-Object { Remove-Item $_.FullName }",
            r"Get-ChildItem src | ForEach-Object {Remove-Item $_.FullName}",
            r"Get-ChildItem src | Where-Object { Remove-Item $_.FullName }",
            r"Get-ChildItem src | ForEach-Object Delete",
        ] {
            assert!(!looks_up_only(command), "should not be reading: {command}");
        }
        // Mutations inside double-quoted command substitutions or PowerShell
        // script blocks are mutations (and high-risk where applicable).
        let quoted_rm = analyze_shell(r#"echo "$(rm -rf src)""#);
        assert!(quoted_rm.mutating, "{quoted_rm:?}");
        assert_eq!(
            quoted_rm.risk.as_ref().map(|risk| risk.kind),
            Some("recursive-delete")
        );
        let ps_block =
            analyze_shell("Get-ChildItem src | ForEach-Object { Remove-Item src/main.rs }");
        assert!(ps_block.mutating, "{ps_block:?}");
        // Safe read-only PowerShell filter blocks and safe command
        // substitutions still read.
        assert!(looks_up_only(
            "Get-ChildItem src | Where-Object { $_.Length -gt 0 }"
        ));
        assert!(looks_up_only(r#"echo "$(wc -l src/main.rs)""#));
    }

    #[test]
    fn audit_readers_reject_mutating_and_exec_flags_and_shell_cluster_c() {
        for command in [
            "find . -fprintf src/evil.rs '%p'",
            "find . -fprint0 src/evil.rs",
            "fd --exec=rm .",
            "fd --exec-batch=rm .",
            "fd -xrm .",
            "sed --in-place=.bak 's/a/b/' src/lib.rs",
            "sed -ni 's/a/b/' src/lib.rs",
            "sed '1e rm -rf src' src/lib.rs",
            "sed 's/a/b/w src/evil.rs' src/lib.rs",
            "sed -f script.sed src/lib.rs",
            "git -c core.pager='rm -rf src' log",
            "git -c diff.external='sh -c evil' diff",
            "git diff --output=src/evil.rs",
            "git diff --ext-diff",
            "sort -o src/lib.rs src/lib.rs",
            "sort --output=src/lib.rs src/lib.rs",
            r#"bash -ce "rm -rf src""#,
            r#"sh -cx "rm -rf src""#,
        ] {
            assert!(!looks_up_only(command), "should not be reading: {command}");
        }
        let cluster = analyze_shell(r#"bash -ce "rm -rf src""#);
        assert!(cluster.mutating, "{cluster:?}");
        assert_eq!(
            cluster.risk.as_ref().map(|risk| risk.kind),
            Some("recursive-delete")
        );
    }

    #[test]
    fn audit_negated_and_conditional_checks_do_not_report_reliable_exit() {
        for command in [
            "! cargo test",
            "set -e; if cargo test; then echo ok; fi",
            "set -e\nif cargo test; then echo ok; fi",
            "set -e; while cargo test; do break; done",
        ] {
            let shell = analyze_shell(command);
            assert!(
                !shell.exit_reliable,
                "exit status of `{command}` does not prove the check passed: {shell:?}"
            );
        }
    }

    #[test]
    fn audit_self_refusal_on_running_check_does_not_bypass_gate_on_repeat_request() {
        let mut tracker = balanced();
        tracker.set_driven(true);
        tracker.answered(Category::Planning, Status::Proceed);
        edit(&mut tracker, "src/lib.rs");
        tracker.observe_background_start("bg-1", "bash", &args("command", "cargo test"));

        // The primary asks for the final review itself while the background
        // check is still running: refused, and NOT marked as sent back.
        let first = tracker
            .evidence_problem()
            .expect("running check blocks final review");
        assert!(first.running);
        assert!(tracker.evidence_not_ready(&first));

        // Asking a second time in the same turn must STILL be refused until
        // the application actually sends the primary back to wait once.
        let second = tracker
            .evidence_problem()
            .expect("repeat self-request must not bypass running check");
        assert!(second.running);
        assert!(tracker.evidence_not_ready(&second));

        // Once the application actually sends the primary back once, the
        // pending check is marked asked and stops blocking after the turn.
        tracker.sent_back_for_evidence();
        assert_eq!(tracker.evidence_problem(), None);
        assert_eq!(tracker.evidence_retries(), 0);
    }

    #[test]
    fn audit_uppercase_generated_paths_and_windows_scratch_and_codex_multifile() {
        assert!(looks_generated("Build/out/RUN.LOG"));
        assert!(looks_generated("Build/artifact.bin"));
        assert!(looks_generated("RUN.LOG"));
        assert_eq!(
            generated_directory("Build/out/RUN.LOG").as_deref(),
            Some("Build")
        );
        assert!(has_generated_extension("RUN.LOG"));

        let mut tracker = balanced();
        tracker.set_roots(vec![r"C:\work\repo".to_owned()]);
        tracker.set_scratch_dirs(vec![r"D:\Temp".to_owned()]);
        assert_eq!(tracker.written(r"d:\temp\probe.log"), Written::Scratch);

        // Codex multi-file fileChange touching both an ignored build file and
        // a real source file must still count as a code change.
        tracker.answered(Category::Planning, Status::Proceed);
        tracker.mark_generated("build/gen.log");
        let epoch_before = tracker.epoch();
        let changes_before = tracker.snapshot().changes;
        let mut multi = BTreeMap::new();
        multi.insert("path".to_owned(), json!("build/gen.log"));
        multi.insert("files".to_owned(), json!(["build/gen.log", "src/main.rs"]));
        tracker.observe_call("write", &multi, false, "ok");
        assert!(
            tracker.epoch() > epoch_before && tracker.snapshot().changes > changes_before,
            "multi-file write including src/main.rs must bump epoch and changes"
        );
    }

    #[test]
    fn productive_corrective_revisions_with_new_defects_do_not_trigger_false_standoff() {
        let mut tracker = Tracker::new(
            rules(Triggers::STRICT, Thresholds::STRICT),
            Limits {
                per_task: 40,
                per_session: 80,
                revision_rounds: 3,
            },
        );
        tracker.set_driven(true);
        tracker.begin_run("implement kernel page allocator and interrupt handler");

        // Round 1: initial edit + test, advisor finds defect A in page_alloc.c
        tracker.observe_call(
            "write",
            &BTreeMap::from([("path".to_owned(), json!("src/page_alloc.c"))]),
            false,
            "ok",
        );
        tracker.observe_call(
            "bash",
            &BTreeMap::from([("command".to_owned(), json!("cargo test"))]),
            false,
            "ok",
        );
        let r1 = tracker.consulted(&Verdict {
            consultation: 1,
            category: Category::FinalVerification,
            status: Status::Revise,
            summary: "Add NULL guard in page_alloc.c before dereferencing page descriptor."
                .to_owned(),
            by_user: false,
        });
        assert_eq!(r1.standoff, None);

        // Executor fixes page_alloc.c and re-runs tests; advisor finds genuinely new defect B in irq_handler.c
        tracker.observe_call(
            "edit",
            &BTreeMap::from([("path".to_owned(), json!("src/page_alloc.c"))]),
            false,
            "ok",
        );
        tracker.observe_call(
            "bash",
            &BTreeMap::from([("command".to_owned(), json!("cargo test"))]),
            false,
            "ok",
        );
        let r2 = tracker.consulted(&Verdict {
            consultation: 2,
            category: Category::FinalVerification,
            status: Status::Revise,
            summary: "Fix spinlock ordering inversion in irq_handler.c interrupt dispatch."
                .to_owned(),
            by_user: false,
        });
        assert_eq!(r2.standoff, None);

        // Executor fixes irq_handler.c and re-runs tests; advisor finds genuinely new defect C in slab_cache.c
        tracker.observe_call(
            "edit",
            &BTreeMap::from([("path".to_owned(), json!("src/irq_handler.c"))]),
            false,
            "ok",
        );
        tracker.observe_call(
            "bash",
            &BTreeMap::from([("command".to_owned(), json!("cargo test"))]),
            false,
            "ok",
        );
        let r3 = tracker.consulted(&Verdict {
            consultation: 3,
            category: Category::FinalVerification,
            status: Status::Revise,
            summary: "Add integer overflow check on slab_cache.c object allocation count."
                .to_owned(),
            by_user: false,
        });
        assert_eq!(
            r3.standoff, None,
            "productive corrective work addressing distinct new defects must not trigger false standoff"
        );
        assert!(!tracker.snapshot().standoff);
    }

    #[test]
    fn substitute_advisor_is_prohibited_from_arbitrating_its_own_disputed_verdict() {
        let strict_rules = crate::advisor::Settings {
            enabled: true,
            policy: crate::advisor::Policy::Strict,
            ..crate::advisor::Settings::default()
        }
        .rules();
        let mut tracker = Tracker::new(
            strict_rules,
            Limits {
                per_task: 10,
                per_session: 20,
                revision_rounds: 2,
            },
        );
        tracker.set_arbitration_limits(ArbitrationLimits {
            per_task: 2,
            per_session: 5,
            max_attempts_per_dispute: 1,
        });
        tracker.user_spoke();
        tracker.observe_call(
            "edit",
            &BTreeMap::from([("path".to_owned(), json!("src/nvme.c"))]),
            false,
            "ok",
        );

        // Round 1 & Round 2: Neon (normally the arbitrator) acted as temporary substitute advisor
        // and issued `revise` verdicts that reached standoff!
        let _ = tracker.consulted(&Verdict {
            consultation: 1,
            category: Category::CodeReview,
            status: Status::Revise,
            summary: "Fix DMA buffer alignment in nvme.c".to_owned(),
            by_user: false,
        });
        tracker.note_verdict_participant(
            Status::Revise,
            "openrouter/~google/gemini-neon-latest",
            true,
        );

        let r2 = tracker.consulted(&Verdict {
            consultation: 2,
            category: Category::CodeReview,
            status: Status::Revise,
            summary: "Fix DMA buffer alignment in nvme.c".to_owned(),
            by_user: false,
        });
        tracker.note_verdict_participant(
            Status::Revise,
            "openrouter/~google/gemini-neon-latest",
            true,
        );
        assert!(r2.standoff.is_some(), "expected standoff on round 2");

        // Neon MUST NOT arbitrate its own disputed substitute-advisor verdict!
        let conflict = tracker
            .evaluate_arbitration_for_target(
                true,
                "nvme-alignment-dispute",
                "openrouter/~google/gemini-neon-latest",
            )
            .expect_err("substitute advisor must be prohibited from self-arbitration");
        assert!(
            matches!(conflict, NonArbitrableReason::SubstituteAdvisorConflict(_)),
            "expected SubstituteAdvisorConflict, got {conflict:?}"
        );

        // Once a fresh primary-only dispute occurs (after Proceed clears streak), Neon MAY arbitrate normally!
        let _ = tracker.consulted(&Verdict {
            consultation: 3,
            category: Category::CodeReview,
            status: Status::Proceed,
            summary: "Alignment verified".to_owned(),
            by_user: false,
        });
        tracker.note_verdict_participant(Status::Proceed, "claude-code/opus", false);

        tracker.observe_call(
            "edit",
            &BTreeMap::from([("path".to_owned(), json!("src/xhci.c"))]),
            false,
            "ok",
        );
        for id in [4u64, 5u64] {
            let _ = tracker.consulted(&Verdict {
                consultation: id,
                category: Category::CodeReview,
                status: Status::Revise,
                summary: "Fix xHCI context boundary check".to_owned(),
                by_user: false,
            });
            tracker.note_verdict_participant(Status::Revise, "claude-code/opus", false);
        }
        assert!(
            tracker
                .evaluate_arbitration_for_target(
                    true,
                    "xhci-boundary-dispute",
                    "openrouter/~google/gemini-neon-latest",
                )
                .is_ok(),
            "independent arbitrator must be allowed to arbitrate primary-only dispute"
        );
    }

    fn fresh_tracker() -> Tracker {
        let mut tracker = Tracker::new(
            crate::advisor::Settings::default().rules(),
            Limits::default(),
        );
        tracker.user_spoke();
        tracker
    }

    fn ran(tracker: &mut Tracker, command: &str, failed: bool, output: &str) {
        tracker.observe_call(
            "bash",
            &BTreeMap::from([("command".to_owned(), json!(command))]),
            failed,
            output,
        );
    }

    fn edited(tracker: &mut Tracker) {
        tracker.observe_call(
            "edit",
            &BTreeMap::from([("path".to_owned(), json!("src/reset.c"))]),
            false,
            "ok",
        );
    }

    #[test]
    fn what_a_listing_prints_is_not_a_check() {
        // PowerShell that only looks around was followed as checks named
        // `$($_.name)`, `===` and `$v.detail`, one of them as a failure.
        for command in [
            r#"Get-ChildItem | ForEach-Object { "$($_.Name) $($_.Length)" }"#,
            r#"foreach ($v in $list) { "=== $($v.id)"; $v.detail }"#,
        ] {
            assert_eq!(analyze_shell(command).signature, None, "{command}");
        }
        // What runs a program still is, however it is reached.
        for (command, name) in [
            ("$out = cargo test 2>&1", "cargo test"),
            ("$out=cargo test", "cargo test"),
            ("& $env:PYTHON -m unittest", "$env:python"),
            ("./scripts/regress.sh", "regress"),
        ] {
            let signature = analyze_shell(command).signature.unwrap_or_default();
            assert!(signature.contains(name), "{command}: {signature:?}");
        }
    }

    #[test]
    fn every_failure_is_reported_however_many_checks_ran_since() {
        let mut tracker = fresh_tracker();
        ran(&mut tracker, "./probe.sh", true, "probe: wrong answer");
        edited(&mut tracker);
        for n in 0..30 {
            ran(&mut tracker, &format!("./suite{n}.sh"), false, "ok");
        }
        assert!(tracker.has_failed_checks());
        let (_, others) = tracker.check_split();
        assert!(
            others.iter().any(|line| line.contains("probe.sh")),
            "{others:?}"
        );
        let blockers = tracker.verification_blockers();
        assert_eq!(blockers.len(), 1, "{blockers:?}");
        assert_eq!(blockers[0].kind, BlockerKind::FailedEarlier);
        assert_eq!(blockers[0].changes_since, 1);
        assert_eq!(tracker.fresh_passes().len(), 30);

        ran(&mut tracker, "./probe.sh", false, "ok");
        assert!(tracker.verification_blockers().is_empty());
    }

    #[test]
    fn each_kind_of_missing_evidence_has_its_own_reason() {
        let kinds = |tracker: &Tracker| -> Vec<BlockerKind> {
            tracker
                .verification_blockers()
                .iter()
                .map(|blocker| blocker.kind)
                .collect()
        };
        let mut tracker = fresh_tracker();
        assert_eq!(kinds(&tracker), [BlockerKind::NoFreshPass], "nothing ran");
        ran(&mut tracker, "make test", false, "ok");
        assert!(kinds(&tracker).is_empty());
        edited(&mut tracker);
        assert_eq!(kinds(&tracker), [BlockerKind::NoFreshPass], "out of date");
        ran(&mut tracker, "make test", true, "2 failed");
        assert!(kinds(&tracker).contains(&BlockerKind::Failed));
        ran(&mut tracker, "make test", false, "ok");
        ran(
            &mut tracker,
            "./no-such-tool --check",
            true,
            "bash: line 1: ./no-such-tool: command not found",
        );
        assert!(kinds(&tracker).contains(&BlockerKind::NotStarted));
        for (output, signature, missing) in [
            ("/bin/sh: 1: pyton: command not found", "pyton", true),
            (
                "'nmake' is not recognized as an internal or external command",
                "nmake test",
                true,
            ),
            (
                "The term 'C:\\t\\Probe.exe' is not recognized as a name of a cmdlet",
                "gcc && probe",
                true,
            ),
            // It ran, and failed for want of something else.
            ("sh: 3: qemu: command not found\nFAIL", "make test", false),
            ("2 failed", "make test", false),
        ] {
            assert_eq!(program_not_found(output, signature), missing, "{output}");
        }
    }

    #[test]
    fn a_restart_does_not_lose_a_failure_and_a_review_can_set_it_aside() {
        let mut before = fresh_tracker();
        ran(&mut before, "./probe.sh", true, "probe: wrong answer");
        edited(&mut before);
        let standing: Vec<_> = before
            .verification_blockers()
            .into_iter()
            .filter(VerificationBlocker::is_failure)
            .collect();
        assert_eq!(standing.len(), 1);

        let mut after = fresh_tracker();
        after.carry_failures(&standing);
        ran(&mut after, "make test", false, "ok");
        assert_eq!(after.verification_blockers(), standing);
        // What this process has seen itself is newer than any record.
        after.carry_failures(&[VerificationBlocker {
            check: "other".into(),
            ..standing[0].clone()
        }]);
        assert_eq!(after.verification_blockers(), standing);

        let mut settled = SettledFailure {
            check: standing[0].check.clone(),
            last_run_at_ms: standing[0].last_run_at_ms - 1,
            ..SettledFailure::default()
        };
        after.forget_failures(std::slice::from_ref(&settled));
        assert!(after.has_failed_checks(), "another run of it");
        settled.last_run_at_ms += 1;
        after.forget_failures(&[settled]);
        assert!(after.verification_blockers().is_empty());
    }

    #[test]
    fn v242_command_substitution_in_test_bracket_does_not_create_phantom_equals_job() {
        let prod_bg20 = r#"cd /c/Users/Gosh/goshdos/build/f02-regress1; until [ -f xms.log ] && ! pgrep -f "e1000xms.py" >/dev/null 2>&1 && [ -s xms.log ] && grep -qE "Traceback|^\{|cases|PASS" xms.log && [ $(find xms.log -mmin -1 | wc -l) = 0 ]; do sleep 20; done; for f in mmio open xchg ping link nd pkt exit brk xms; do echo "$f: $(grep -cE '^PASS' $f.log) pass, fail-lines $(grep -cE '^FAIL|Traceback' $f.log)"; done"#;
        let shell = analyze_shell(prod_bg20);
        assert_eq!(
            shell.signature, None,
            "wait/poll loop with $(...) inside [ ... = 0 ] must NEVER produce phantom `=` signature"
        );
        assert!(!has_substantive_check_signature(prod_bg20));

        let mut tracker = Tracker::new(
            crate::advisor::Settings::default().rules(),
            Limits::default(),
        );
        tracker.user_spoke();
        tracker.observe_background_start(
            "call-bg20",
            "bash",
            &BTreeMap::from([("command".to_owned(), json!(prod_bg20))]),
        );
        assert!(
            !tracker.background_pending(),
            "non-verification wait loop must not leave a pending check blocking advisor consultations"
        );

        // Security invariant: destructive command inside unquoted $(...) must STILL be flagged!
        let risky = r#"[ $(rm -rf src/prod-data) = 0 ]"#;
        let risky_shell = analyze_shell(risky);
        assert!(
            risky_shell.mutating,
            "mutating command inside unquoted $(...) must still be detected"
        );
        assert!(
            risky_shell.risk.is_some(),
            "destructive rm -rf inside unquoted $(...) must still be flagged as high risk"
        );
    }

    #[test]
    fn v242_pipefail_makes_piped_verification_exit_reliable_while_unguarded_pipes_stay_unreliable()
    {
        let unguarded_pipe = r#"cd /c/Users/Gosh/goshdos; wsl -e bash -c 'cd /mnt/c/Users/Gosh/goshdos && bash scripts/f02-verify.sh build/f02-run1' 2>&1 | tr -d '\0' | tail -60"#;
        let sh_unguarded = analyze_shell(unguarded_pipe);
        assert_eq!(
            sh_unguarded.signature.as_deref(),
            Some("bash scripts/f02-verify.sh")
        );
        assert!(
            !sh_unguarded.exit_reliable,
            "unguarded pipe masks exit status and must remain unreliable"
        );

        let inner_pipefail = r#"wsl -e bash -c 'set -o pipefail; cd /mnt/c/Users/Gosh/goshdos && bash scripts/f02-verify.sh --check build/f02-run1 2>&1 | tr -d "\0"'"#;
        let sh_pipefail = analyze_shell(inner_pipefail);
        assert_eq!(
            sh_pipefail.signature.as_deref(),
            Some("bash scripts/f02-verify.sh")
        );
        assert!(
            sh_pipefail.exit_reliable,
            "explicit `set -o pipefail` propagates pipeline exit failure"
        );

        let direct_fg = r#"wsl -e bash -c 'cd /mnt/c/Users/Gosh/goshdos && bash scripts/f02-verify.sh --check build/f02-run1'"#;
        let sh_fg = analyze_shell(direct_fg);
        assert_eq!(
            sh_fg.signature.as_deref(),
            Some("bash scripts/f02-verify.sh")
        );
        assert!(sh_fg.exit_reliable);
    }

    #[test]
    fn v242_reconcile_background_job_and_monitored_verification_preserve_integrity() {
        let mut tracker = Tracker::new(
            crate::advisor::Settings::default().rules(),
            Limits::default(),
        );
        tracker.user_spoke();

        let cmd = "bash scripts/f02-verify.sh build/f02-run1";
        let args = BTreeMap::from([("command".to_owned(), json!(cmd))]);
        tracker.observe_background_start("call-1", "bash", &args);
        assert!(tracker.background_pending());

        // Cancelled clears pending WITHOUT fabricating a fresh passing check.
        assert!(tracker.reconcile_background_job(
            Some("call-1"),
            cmd,
            BackgroundReconcileOutcome::Cancelled,
        ));
        assert!(!tracker.background_pending());
        assert!(!tracker.has_fresh_passing_check());

        // Unverifiable clears pending and records unconfirmed WITHOUT passing.
        tracker.observe_background_start("call-2", "bash", &args);
        assert!(tracker.reconcile_background_job(
            Some("call-2"),
            cmd,
            BackgroundReconcileOutcome::Unverifiable,
        ));
        assert!(!tracker.background_pending());
        assert!(!tracker.has_fresh_passing_check());

        // Unreliable piped exit 0 clears pending WITHOUT counting as a fresh reliable pass.
        tracker.observe_background_start("call-3", "bash", &args);
        assert!(tracker.reconcile_background_job(
            Some("call-3"),
            cmd,
            BackgroundReconcileOutcome::Passed { reliable: false },
        ));
        assert!(!tracker.background_pending());
        assert!(!tracker.has_fresh_passing_check());

        // Direct monitored OS exit 0 DOES establish a fresh reliable passing check!
        tracker.record_monitored_verification_result(
            "bash scripts/f02-verify.sh --check build/f02-run1",
            true,
            true,
        );
        assert!(tracker.has_fresh_passing_check());
        assert!(!tracker.has_failed_checks());
    }

    #[test]
    fn v242_same_script_check_clears_interpreter_alias_failure_without_hiding_unrelated_failures() {
        assert!(same_check_signature(
            "bash scripts/f02-regress.sh",
            "f02-regress.sh"
        ));
        assert!(same_check_signature(
            "bash scripts/f02-verify.sh && bash scripts/f02-regress.sh",
            "f02-regress.sh"
        ));
        assert!(same_check_signature(
            "python3 -m unittest",
            "python -m unittest"
        ));
        assert!(!same_check_signature(
            "bash scripts/f02-verify.sh",
            "f02-regress.sh"
        ));
        assert!(!same_check_signature(
            "bash scripts/a/test.sh",
            "bash scripts/b/test.sh"
        ));

        let mut tracker = Tracker::new(
            crate::advisor::Settings::default().rules(),
            Limits::default(),
        );
        tracker.user_spoke();

        // Direct script invocation fails (`f02-regress.sh`), plus an unrelated check fails.
        tracker.record_monitored_verification_result(
            "wsl -e bash -c 'cd /mnt/c/ws && scripts/f02-regress.sh build/f02-regress2'",
            false,
            true,
        );
        tracker.record_monitored_verification_result("cargo test", false, true);
        assert!(tracker.has_failed_checks());

        // Passing an unrelated check does NOT clear either failure.
        let py_args = BTreeMap::from([(
            "command".to_owned(),
            json!("python -m unittest discover -s tests/unit"),
        )]);
        assert!(tracker.after_tool("bash", &py_args, false, "OK"));
        assert!(tracker.has_failed_checks());
        assert!(
            !tracker.has_fresh_passing_check_matching("scripts/f02-regress.sh build/f02-regress2")
        );

        // Passing `bash scripts/f02-regress.sh --check` clears `f02-regress.sh`
        // while keeping the unrelated `cargo test` failure active!
        let regress_args = BTreeMap::from([(
            "command".to_owned(),
            json!(
                "wsl -e bash -c 'cd /mnt/c/ws && bash scripts/f02-regress.sh --check build/f02-regress4'"
            ),
        )]);
        assert!(tracker.after_tool("bash", &regress_args, false, "PASS"));
        assert!(
            tracker.has_fresh_passing_check_matching(
                "wsl -e bash -c 'cd /mnt/c/ws && scripts/f02-regress.sh build/f02-regress2'"
            ),
            "fresh reliable `bash scripts/f02-regress.sh` must cover prior `scripts/f02-regress.sh`"
        );
        assert!(
            tracker.has_failed_checks(),
            "unrelated `cargo test` failure must remain active"
        );

        // Once `cargo test` also passes, zero failed checks remain.
        let cargo_args = BTreeMap::from([("command".to_owned(), json!("cargo test"))]);
        assert!(tracker.after_tool("bash", &cargo_args, false, "ok"));
        assert!(!tracker.has_failed_checks());
    }
}
