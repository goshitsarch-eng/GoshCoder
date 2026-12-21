//! Planner and review primitives for the Ratatui runtime.
//!
//! This module is intentionally independent of the executable's command
//! dispatch.  A future runtime integration can register [`Manager::tool`],
//! persist [`State`] through [`crate::session::SessionRuntime::record_custom`],
//! route [`Manager::before_tool_call`] before workspace writes, and invoke
//! [`Manager::prepare_next_turn`] after assistant messages.  Keeping those
//! joins outside this module makes the state machine testable and prevents a
//! planner state from being accidentally shared by separate sessions.
//!
//! The browser reviewer is similarly an adapter behind [`Reviewer`].  It
//! binds only a loopback listener, requires a one-time decision token, checks
//! the request Host header, and has no dependency on a particular terminal
//! frontend.  Ratatui callers can instead render [`ReviewDocument`] and pass a
//! decision to the same workflow.

use std::{
    collections::BTreeMap,
    fmt::{self, Write as FmtWrite},
    fs::{self, File},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Host, Url};
use uuid::Uuid;

use crate::{agent, llm};

/// The model-visible name of the plan approval tool.
pub const SUBMIT_TOOL_NAME: &str = "planner_submit_plan";
/// The model-visible name of the executing-phase progress tool, upstream's
/// `plannotator_mark_done` (Plannotator 0.27.14, `apps/pi-extension/index.ts`).
pub const MARK_DONE_TOOL_NAME: &str = "planner_mark_done";
/// What a coding agent GoshCoder runs is told with each message while a
/// plan is being made. Such an agent uses its own tools, held read-only for
/// the phase, and has none of the Planner's: it answers with the plan,
/// which GoshCoder writes to [`AGENT_PLAN_FILE`] and puts up for the same
/// review `planner_submit_plan` opens.
pub const AGENT_PLANNING_NOTE: &str = "[Planning] Do not change anything yet: no edits, and no commands that change files or state. Read and search to understand what is needed. If something only the user can decide is unclear, ask and stop there. Otherwise reply with the complete plan in Markdown and nothing else: a first line `# <title>`, then Context, Approach, Files to modify, a `## Steps` section in which every step is its own unindented `- [ ] ` line, and Verification. The plan is shown to the user, who approves it or sends back changes; you will be told which.";
/// Where a plan made by a coding agent GoshCoder runs is written for review.
pub const AGENT_PLAN_FILE: &str = "PLAN.md";
/// The only tools registered, and allowed to run, while planning.
///
/// Upstream keeps every active tool and gates only `write`/`edit`
/// (`apps/pi-extension/index.ts` `tool_call`), trusting the planning prompt for
/// the rest. GoshCoder sessions also carry desktop control, gateway
/// connector calls and Ralph, which act outside the workspace or write to
/// it, so planning here is an allow-list: reading and searching, web
/// search, connector discovery, and Markdown plan edits (the path gate in
/// [`Manager::before_tool_call`] still applies to `write` and `edit`). A
/// tool the session never had is not added by being listed here.
pub const PLANNING_TOOLS: &[&str] = &[
    "read",
    "ls",
    "grep",
    "find",
    "write",
    "edit",
    "web_search",
    "aperture_connector_list",
    "aperture_connector_tool_search",
    "aperture_connector_tool_describe",
    // Asking the advisor about a plan changes nothing in the workspace.
    crate::advisor::TOOL_NAME,
    SUBMIT_TOOL_NAME,
];
/// Largest Markdown plan that can be approved.
pub const MAX_PLAN_BYTES: usize = 2 * 1024 * 1024;
/// Largest document assembled for annotation.
pub const MAX_ANNOTATION_BYTES: usize = 2 * 1024 * 1024;
/// Largest diff accepted by a code-review request.
pub const MAX_REVIEW_DIFF_BYTES: usize = 4 * 1024 * 1024;
/// Maximum request headers accepted by the local review server.
pub const MAX_REVIEW_HEADER_BYTES: usize = 16 * 1024;
/// Maximum form or JSON decision body accepted by the local review server.
pub const MAX_REVIEW_DECISION_BYTES: usize = 2 * 1024 * 1024;
/// Longest one review connection may take from accept to its response. A
/// browser that stalls mid-request would otherwise pin the review thread
/// while the tab the user actually submits from waits in the accept backlog.
const REVIEW_CONNECTION_DEADLINE: Duration = Duration::from_secs(30);
/// Bounds one socket read so cancellation and the connection deadline are
/// rechecked between reads.
const REVIEW_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// System-prompt suffix used while the planner is collecting a plan.
///
/// The text follows `phases.planning.instructions` in upstream's
/// `apps/pi-extension/plannotator.json` (Plannotator 0.29.20), adapted to
/// GoshCoder: the planning tools are an allow-list without a shell, the
/// checklist must sit at the start of a line for the parser to read it, and
/// the tool is `planner_submit_plan`.
pub const PLANNING_PROMPT: &str = r#"

[PLANNER - PLANNING PHASE]
You are in plan mode. This supersedes every earlier Planner instruction in this conversation, including any earlier notice that plan mode was off. You MUST NOT make any changes to the codebase — no edits, no commits, no installs, no destructive commands. During planning you may only write or edit markdown files (.md, .mdx) inside the working directory.

Shell commands, and tools that act outside the workspace, are unavailable while planning. Use the available reading and searching tools to explore the codebase. Web search is fine.

## Iterative Planning Workflow

You are pair-planning with the user. Explore the code to build context, then write your findings into a markdown plan file as you go. The plan starts as a rough skeleton and gradually becomes the final plan.

### Picking a plan file

Choose a descriptive filename for your plan. Convention: `PLAN.md` at the repo root for a single focused plan, or `plans/<short-name>.md` for projects that keep multiple plans. Reuse the same filename across revisions of the same plan so the reviewer sees what changed.

### The Loop

Repeat this cycle until the plan is complete:

1. **Explore** — Use the available reading and searching tools to understand the codebase. Actively search for existing functions, utilities, and patterns that can be reused — avoid proposing new code when suitable implementations already exist.
2. **Update the plan file** — After each discovery, immediately capture what you learned in the plan. Don't wait until the end. Use the available file tools to create the initial draft and make targeted updates.
3. **Ask the user** — When you hit an ambiguity or decision you can't resolve from code alone, ask. Then go back to step 1.

### First Turn

Start by quickly scanning key files to form an initial understanding of the task scope. Then write a skeleton plan (headers and rough notes) and ask the user your first round of questions. Don't explore exhaustively before engaging the user.

### Asking Good Questions

- Never ask what you could find out by reading the code.
- Batch related questions together.
- Focus on things only the user can answer: requirements, preferences, tradeoffs, edge-case priorities.
- Scale depth to the task — a vague feature request needs many rounds; a focused bug fix may need one or none.

### Plan File Structure

Your plan file should use markdown with clear sections:
- **Context** — Why this change is being made: the problem, what prompted it, the intended outcome.
- **Approach** — Your recommended approach only, not all alternatives considered.
- **Files to modify** — List the critical file paths that will be changed.
- **Reuse** — Reference existing functions and utilities you found, with their file paths.
- **Steps** — The implementation checklist. Write each step as its own unindented "- [ ]" line; the approved checklist is read from exactly those lines, and a plan without one cannot be submitted.
- **Verification** — How to test the changes end-to-end (run the code, run tests, manual checks).

For example:

- [ ] Step 1 description
- [ ] Step 2 description

Keep the plan concise enough to scan quickly, but detailed enough to execute effectively.

### When to Submit

Your plan is ready when you've addressed all ambiguities and it covers: what to change, which files to modify, what existing code to reuse, and how to verify. Call planner_submit_plan with the path to your plan file to submit it for review.

### Revising After Feedback

When the user denies a plan with feedback:
1. Read the plan file to see the current plan.
2. Make targeted changes addressing the feedback — do NOT rewrite the entire file.
3. Call planner_submit_plan again with the same filePath to resubmit.

### Ending Your Turn

Your turn should only end by either:
- Asking the user a question to gather more information.
- Calling planner_submit_plan when the plan is ready for review.

Do not end your turn without doing one of these two things."#;

/// System-prompt suffix kept while idle after plan mode ended in this
/// process, following upstream's `PLAN_MODE_OFF_NOTICE`
/// (`apps/pi-extension/index.ts`, #1320). Removing the planning text alone is
/// not enough: the model's own plan-mode turns and the blocked tool results
/// stay in the conversation and keep steering it.
///
/// Upstream delivers the notice as a hidden conversation message. GoshCoder's
/// planner already owns a system-prompt suffix, and the notice takes the
/// place of the one the transition removes, so it costs no extra prompt-cache
/// miss and stays for the rest of the idle session as upstream's anchored
/// notice does.
pub const PLAN_MODE_OFF_PROMPT: &str = r#"

[PLANNER - PLAN MODE OFF]
Planner plan mode has ended. Disregard all earlier Planner planning or execution instructions from this session: the planning restrictions (markdown-only writes, no shell, plan submission for review) and the execution checklist protocol (planner_mark_done and [DONE:n] markers) no longer apply, and the Planner tools are no longer available. Respond and use this session's tools normally. If the user wants planning again, they will re-enable plan mode."#;

/// Appended to code-review findings sent to the agent: upstream's
/// `DEFAULT_REVIEW_DENIED_SUFFIX` (`packages/shared/prompts.ts`, #1065).
/// Review comments are input to verify, not edits to apply.
pub const REVIEW_DENIED_SUFFIX: &str = "\n\nTreat the findings above as unverified review input. Inspect every finding against the actual code; do not assume automated feedback is correct. For each finding, give a clear verdict (Confirmed / Partly / Not a bug / Intended) with concise code evidence. Say whether it was introduced by the current changes, was pre-existing, or reflects deliberate scope.\n\nReview only the incoming findings. Do not independently review the rest of the diff or search for issues that were not submitted.\n\nDo not change any code until we have discussed the verdicts and validated findings.";

/// Planner phase persisted as a custom session payload.
///
/// [`Phase::Unknown`] is deliberate: old or newer session files must be
/// deserializable so [`Manager::new`] can recover to idle with a warning rather
/// than making a whole session impossible to open.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Phase {
    #[default]
    Idle,
    Planning,
    Executing,
    Unknown(String),
}

impl Phase {
    /// Returns the stable serialized spelling of this phase.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Idle => "idle",
            Self::Planning => "planning",
            Self::Executing => "executing",
            Self::Unknown(value) => value,
        }
    }

    fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }
}

impl Serialize for Phase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Phase {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "idle" => Self::Idle,
            "planning" => Self::Planning,
            "executing" => Self::Executing,
            _ => Self::Unknown(value),
        })
    }
}

/// One positional checklist task extracted from an approved plan.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ChecklistItem {
    pub step: usize,
    pub text: String,
    #[serde(default)]
    pub completed: bool,
}

/// Durable planner state.
///
/// The state belongs to a workspace rather than to one session.  The runtime
/// keeps the authoritative copy in a per-workspace file under the agent
/// directory ([`crate::planner_runtime::WorkspaceStateStore`]), so every
/// window open on one repository shares one plan mode and a `-no-session`
/// run keeps it.  The same state is also recorded as a session `custom`
/// entry, which is the fallback when the workspace file does not exist.
///
/// The shape is GoshCoder's own. Upstream's `plannotator` entry is
/// `{phase, lastSubmittedPath, savedState, phaseAddedTools, framingDelivered,
/// idleNoticePending}` (`apps/pi-extension/index.ts` `persistState`) and
/// rebuilds the checklist from the session's messages; this one carries the
/// checklist itself because the state outlives any one session.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    #[serde(default)]
    pub phase: Phase,
    #[serde(rename = "planPath", default, skip_serializing_if = "String::is_empty")]
    pub plan_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ChecklistItem>,
    /// SHA-256 of the source plan used to derive `items`.
    #[serde(rename = "planHash", default, skip_serializing_if = "String::is_empty")]
    pub plan_hash: String,
}

/// Callback invoked after a state transition that must be persisted.
pub type StateCallback = Arc<dyn Fn(State) + Send + Sync + 'static>;
/// Callback used for recoverable restored-state failures.
pub type WarningCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;
/// Wraps a tool in a session-level check that runs before the tool does.
pub type ToolGate = Arc<dyn Fn(agent::Tool) -> agent::Tool + Send + Sync + 'static>;
/// Looks at the plan a coding agent answered with, given the path it was
/// saved to, before the user is asked to approve it. What it returns is
/// said to the agent in place of the review; `None` lets the review open.
pub type AgentPlanCheck = Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>;

/// Construction options for [`Manager`].
#[derive(Default)]
pub struct Options {
    /// State restored from the current session, if any.
    pub initial: Option<State>,
    /// Receives every normal phase or checklist mutation.
    pub on_change: Option<StateCallback>,
    /// Receives a corrupt phase or an unreadable changed plan warning.
    pub warn: Option<WarningCallback>,
}

/// Whether normal tools, planning-only tools, or implementation tools should
/// be registered for the current phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolAccess {
    Idle,
    Planning,
    Executing,
}

/// A decision returned by a human reviewer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Decision {
    pub approved: bool,
    pub feedback: String,
}

/// Content passed to a human reviewer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewRequest {
    pub title: String,
    pub markdown: String,
}

impl ReviewRequest {
    #[must_use]
    pub fn new(title: impl Into<String>, markdown: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            markdown: markdown.into(),
        }
    }
}

/// A recoverable cancellation or a non-recoverable review failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReviewError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for ReviewError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("review cancelled"),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ReviewError {}

/// Frontend-independent human-review interface.
///
/// Implementations that support resubmission history should override
/// [`Self::review_version`].  The default preserves compatibility with simple
/// terminal dialogs and test reviewers.
pub trait Reviewer: Send + Sync {
    fn review(
        &self,
        cancellation: &agent::CancellationToken,
        request: &ReviewRequest,
    ) -> Result<Decision, ReviewError>;

    fn review_version(
        &self,
        cancellation: &agent::CancellationToken,
        request: &ReviewRequest,
        _previous: &str,
    ) -> Result<Decision, ReviewError> {
        self.review(cancellation, request)
    }
}

/// Errors from planner construction, safe plan reads, or an infrastructure
/// review failure.  Validation failures in [`Manager::submit`] intentionally
/// become model-facing [`SubmitResult`] text, as they did in the Go tool.
#[derive(Debug)]
pub enum PlannerError {
    InvalidWorkspace {
        path: PathBuf,
        reason: String,
    },
    InvalidPlanPath,
    NotRegularPlan {
        path: PathBuf,
    },
    PlanTooLarge {
        limit: usize,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Review(ReviewError),
}

impl fmt::Display for PlannerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorkspace { path, reason } => {
                write!(
                    formatter,
                    "workspace {} is invalid: {reason}",
                    path.display()
                )
            }
            Self::InvalidPlanPath => formatter
                .write_str("plan file must be a markdown file (.md or .mdx) inside the workspace"),
            Self::NotRegularPlan { .. } => formatter.write_str("not a regular file"),
            Self::PlanTooLarge { limit } => write!(formatter, "plan exceeds {limit} bytes"),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "{action} {}: {source}", path.display()),
            Self::Review(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PlannerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Review(error) => Some(error),
            _ => None,
        }
    }
}

pub type PlannerResult<T> = Result<T, PlannerError>;

/// What a plan submission came to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Submission {
    /// The plan is approved and the phase is now executing. `notes` are
    /// what the reviewer added for the implementation.
    Approved { notes: String },
    /// The reviewer wants changes.
    Denied { feedback: String },
    /// Nothing was reviewed, or the review did not count; the text says
    /// why, in words for the model.
    Refused(String),
}

impl Submission {
    fn refused(text: impl Into<String>) -> Self {
        Self::Refused(text.into())
    }
}

/// Model-facing result of a submit attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmitResult {
    pub text: String,
    pub approved: bool,
}

impl SubmitResult {
    fn message(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            approved: false,
        }
    }

    fn approved(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            approved: true,
        }
    }

    fn into_agent_result(self) -> agent::ToolResult {
        let mut result = agent::ToolResult::text(self.text);
        if self.approved {
            result.details = Some(json!({"approved": true}));
        }
        result
    }
}

/// Model-facing result of a `planner_mark_done` call. `step` is set when the
/// step was recorded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkDoneResult {
    pub text: String,
    pub step: Option<usize>,
}

impl MarkDoneResult {
    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            step: None,
        }
    }
}

/// Result of applying an assistant message before the next model turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannerTurnUpdate {
    pub system_prompt: String,
    pub completed_steps: usize,
    pub phase: Phase,
    pub tool_access: ToolAccess,
}

/// The result of the planner's pre-tool write gate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolGateResult {
    pub block: bool,
    pub reason: String,
}

#[derive(Clone)]
pub struct Manager {
    inner: Arc<Mutex<ManagerInner>>,
}

struct ManagerInner {
    root: PathBuf,
    state: State,
    reviewer: Option<Arc<dyn Reviewer>>,
    on_change: Option<StateCallback>,
    warn: Option<WarningCallback>,
    /// The text a reviewer last saw for each plan file, so a resubmission of
    /// the same file shows what changed. Upstream keys plan history per plan
    /// (`packages/shared/storage.ts` `generateSlug`); a new planning cycle or
    /// an approval starts over, so one plan is never diffed against another.
    reviewed_plans: BTreeMap<PathBuf, String>,
    /// The executing framing, built once per plan identity. Re-rendering the
    /// checklist after every completed step would rewrite the system prompt
    /// and discard the provider's prompt cache each time (upstream #922,
    /// #1381); progress reaches the model through `planner_mark_done` results.
    executing_framing: Option<(String, String)>,
    /// Plan mode ended in this process, so the idle prompt carries
    /// [`PLAN_MODE_OFF_PROMPT`] until planning starts again.
    plan_mode_ended: bool,
    /// The plan review in flight and its id. Leaving planning cancels it, as
    /// upstream's `returnToIdle` stops the pending review, so the browser tab
    /// does not wait on a decision nothing would apply.
    review: Option<(u64, agent::CancellationToken)>,
    next_review: u64,
    /// Wraps `planner_submit_plan` when the session has something to say
    /// before a plan reaches the user (the advisor's plan review).
    submit_gate: Option<ToolGate>,
    agent_plan_check: Option<AgentPlanCheck>,
}

impl ManagerInner {
    /// Bookkeeping every phase change shares. `before` is the phase the
    /// state had before the caller changed it.
    fn after_transition(&mut self, before: &Phase) {
        let now = self.state.phase.clone();
        if *before == now {
            return;
        }
        let was_active = matches!(before, Phase::Planning | Phase::Executing);
        match now {
            Phase::Planning => {
                self.plan_mode_ended = false;
                self.reviewed_plans.clear();
            }
            Phase::Executing => self.reviewed_plans.clear(),
            Phase::Idle | Phase::Unknown(_) => {
                if was_active {
                    self.plan_mode_ended = true;
                }
            }
        }
        if *before == Phase::Planning
            && let Some((_, review)) = self.review.take()
        {
            review.cancel();
        }
        self.executing_framing = None;
    }

    fn prompt_suffix(&mut self) -> String {
        match self.state.phase {
            Phase::Planning => PLANNING_PROMPT.to_owned(),
            Phase::Executing => {
                let key = format!("{}\0{}", self.state.plan_path, self.state.plan_hash);
                if let Some((cached, framing)) = &self.executing_framing
                    && *cached == key
                {
                    return framing.clone();
                }
                let framing = executing_framing(&self.state);
                self.executing_framing = Some((key, framing.clone()));
                framing
            }
            Phase::Idle | Phase::Unknown(_) => {
                if self.plan_mode_ended {
                    PLAN_MODE_OFF_PROMPT.to_owned()
                } else {
                    String::new()
                }
            }
        }
    }
}

impl Manager {
    /// Creates one session-owned planner manager.
    ///
    /// The root must be an existing directory so the plan reader can use a
    /// canonical confinement root.  This matches the existing Rust workspace
    /// helpers and avoids making a lexical path check appear race-free.
    pub fn new(
        root: impl AsRef<Path>,
        reviewer: Option<Arc<dyn Reviewer>>,
        options: Options,
    ) -> PlannerResult<Self> {
        let requested = root.as_ref();
        let canonical =
            fs::canonicalize(requested).map_err(|source| PlannerError::InvalidWorkspace {
                path: requested.to_path_buf(),
                reason: source.to_string(),
            })?;
        let metadata =
            fs::metadata(&canonical).map_err(|source| PlannerError::InvalidWorkspace {
                path: canonical.clone(),
                reason: source.to_string(),
            })?;
        if !metadata.is_dir() {
            return Err(PlannerError::InvalidWorkspace {
                path: canonical,
                reason: "not a directory".to_owned(),
            });
        }

        let (state, invalid_phase) = known_or_idle(options.initial.unwrap_or_default());
        let manager = Self {
            inner: Arc::new(Mutex::new(ManagerInner {
                root: canonical,
                state,
                reviewer,
                on_change: options.on_change,
                warn: options.warn,
                reviewed_plans: BTreeMap::new(),
                executing_framing: None,
                plan_mode_ended: false,
                review: None,
                next_review: 0,
                submit_gate: None,
                agent_plan_check: None,
            })),
        };

        if let Some(phase) = invalid_phase {
            manager.warn(format!(
                "ignoring an unrecognized saved Planner phase {phase:?}; starting idle"
            ));
        }
        let needs_rehydrate = {
            let inner = lock(&manager.inner);
            inner.state.phase == Phase::Executing && !inner.state.plan_path.is_empty()
        };
        if needs_rehydrate {
            manager.rehydrate_checklist();
        }
        Ok(manager)
    }

    /// Replaces the reviewer used by future submissions.
    pub fn set_reviewer(&self, reviewer: Option<Arc<dyn Reviewer>>) {
        lock(&self.inner).reviewer = reviewer;
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn root(&self) -> PathBuf {
        lock(&self.inner).root.clone()
    }

    /// Takes a deep, session-safe snapshot of the planner state.
    #[must_use]
    pub fn state(&self) -> State {
        lock(&self.inner).state.clone()
    }

    /// Starts planning without discarding a previous approved-plan record.
    pub fn enter(&self) {
        self.set_phase(Phase::Planning);
    }

    /// Leaves planner mode without discarding a previous approved-plan record.
    pub fn exit(&self) {
        self.set_phase(Phase::Idle);
    }

    /// Toggles idle/planning.  Executing also toggles to idle, matching the
    /// previous `/planner` command behavior.
    pub fn toggle(&self) -> Phase {
        let (state, callback) = {
            let mut inner = lock(&self.inner);
            let before = inner.state.phase.clone();
            inner.state.phase = if before == Phase::Idle {
                Phase::Planning
            } else {
                Phase::Idle
            };
            inner.after_transition(&before);
            (inner.state.clone(), inner.on_change.clone())
        };
        publish(callback, state.clone());
        state.phase
    }

    /// Indicates which workspace tool set an integration should register.
    #[must_use]
    pub fn tool_access(&self) -> ToolAccess {
        match self.state().phase {
            Phase::Planning => ToolAccess::Planning,
            Phase::Executing => ToolAccess::Executing,
            Phase::Idle | Phase::Unknown(_) => ToolAccess::Idle,
        }
    }

    /// Appends the current planner instruction to a base system prompt.
    #[must_use]
    pub fn prompt(&self, base: impl AsRef<str>) -> String {
        let suffix = lock(&self.inner).prompt_suffix();
        format!("{}{}", base.as_ref(), suffix)
    }

    /// Applies completion markers in `message`, then builds all values a host
    /// needs to apply before requesting the next model turn.
    #[must_use]
    pub fn prepare_next_turn(
        &self,
        base_prompt: impl AsRef<str>,
        message: &llm::AssistantMessage,
    ) -> PlannerTurnUpdate {
        let completed_steps = self.track_assistant(message);
        let system_prompt = self.prompt(base_prompt);
        let state = self.state();
        PlannerTurnUpdate {
            system_prompt,
            completed_steps,
            phase: state.phase.clone(),
            tool_access: match state.phase {
                Phase::Planning => ToolAccess::Planning,
                Phase::Executing => ToolAccess::Executing,
                Phase::Idle | Phase::Unknown(_) => ToolAccess::Idle,
            },
        }
    }

    /// Returns a block only for a tool action forbidden during planning:
    /// any tool outside [`PLANNING_TOOLS`], and a `write` or `edit` outside a
    /// Markdown file in the workspace.
    #[must_use]
    pub fn before_tool_call(&self, call: &llm::ToolCall) -> Option<ToolGateResult> {
        if self.state().phase != Phase::Planning {
            return None;
        }
        if call.name == "bash" {
            return Some(ToolGateResult {
                block: true,
                reason:
                    "Planner: shell commands are disabled during planning because they can modify the workspace."
                        .to_owned(),
            });
        }
        if !is_planning_tool(&call.name) {
            return Some(ToolGateResult {
                block: true,
                reason: format!(
                    "Planner: {} is unavailable during planning. Only reading, searching, web search, and Markdown plan edits are allowed until the plan is approved.",
                    call.name
                ),
            });
        }
        if call.name != "write" && call.name != "edit" {
            return None;
        }
        let path = call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        (!self.is_plan_path_allowed(path)).then(|| ToolGateResult {
            block: true,
            reason: format!(
                "Planner: during planning, writes and edits are limited to markdown files inside the workspace. Blocked: {path}"
            ),
        })
    }

    /// Builds the sequential model-facing submit tool using the existing Rust
    /// agent runtime types.
    #[must_use]
    pub fn tool(&self) -> agent::Tool {
        let manager = self.clone();
        let mut tool = agent::Tool::new(
            SUBMIT_TOOL_NAME,
            "Submit Plan",
            "Submit your Planner plan for user review. Call this only while Planner planning mode is active, after writing your plan as a markdown file inside the working directory. Pass the path to the plan file (e.g. PLAN.md or plans/auth.md). The user reviews the plan in the browser and can approve it, deny it with feedback, or annotate it. If denied, edit the same file in place, then call this again with the same path.",
            submit_tool_schema(),
            move |cancellation, _, parameters, _| {
                let path = parameters
                    .get("filePath")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                manager
                    .submit(&cancellation, path)
                    .map(SubmitResult::into_agent_result)
                    .map_err(|error| error.to_string())
            },
        );
        tool.execution_mode = Some(agent::ToolExecutionMode::Sequential);
        let gate = lock(&self.inner).submit_gate.clone();
        match gate {
            Some(gate) => gate(tool),
            None => tool,
        }
    }

    /// Installs a check that runs before every plan submission. The model
    /// advisor uses it to see a plan before the user is asked to approve it.
    pub fn set_submit_gate(&self, gate: Option<ToolGate>) {
        lock(&self.inner).submit_gate = gate;
    }

    /// [`Self::set_submit_gate`] for a plan no tool submits: the one a
    /// coding agent GoshCoder runs answers with.
    pub fn set_agent_plan_check(&self, check: Option<AgentPlanCheck>) {
        lock(&self.inner).agent_plan_check = check;
    }

    /// The check installed with [`Self::set_agent_plan_check`].
    #[must_use]
    pub fn agent_plan_check(&self) -> Option<AgentPlanCheck> {
        lock(&self.inner).agent_plan_check.clone()
    }

    /// Builds the executing-phase `planner_mark_done` tool, upstream's
    /// `plannotator_mark_done`. A tool call is recorded more reliably than a
    /// `[DONE:n]` marker in prose, which stays the fallback.
    #[must_use]
    pub fn mark_done_tool(&self) -> agent::Tool {
        let manager = self.clone();
        agent::Tool::new(
            MARK_DONE_TOOL_NAME,
            "Mark Plan Step Done",
            "Mark one approved-plan checklist step complete. Call this immediately after finishing each step and before starting the next one.",
            mark_done_tool_schema(),
            move |_, _, parameters, _| {
                let result = match parameters.get("step").and_then(plan_step_number) {
                    Some(step) => manager.mark_done(step),
                    None => MarkDoneResult::error(format!(
                        "Error: Plan checklist step {} does not exist.",
                        parameters.get("step").map_or_else(
                            || "(missing)".to_owned(),
                            std::string::ToString::to_string
                        )
                    )),
                };
                let mut tool_result = agent::ToolResult::text(result.text);
                tool_result.details = Some(match result.step {
                    Some(step) => json!({"completed": true, "step": step}),
                    None => json!({"completed": false}),
                });
                Ok(tool_result)
            },
        )
    }

    /// Marks one approved-plan step complete and reports what remains.
    /// Completing the last step ends plan mode, as `[DONE:n]` does.
    pub fn mark_done(&self, step: usize) -> MarkDoneResult {
        let (result, state, callback) = {
            let mut inner = lock(&self.inner);
            if inner.state.phase != Phase::Executing {
                return MarkDoneResult::error("Error: No approved plan is executing.");
            }
            let Some(item) = inner.state.items.iter_mut().find(|item| item.step == step) else {
                return MarkDoneResult::error(format!(
                    "Error: Plan checklist step {step} does not exist."
                ));
            };
            let changed = !item.completed;
            item.completed = true;
            let finished = inner.state.items.iter().all(|item| item.completed);
            if finished {
                inner.state.phase = Phase::Idle;
                inner.after_transition(&Phase::Executing);
            }
            let total = inner.state.items.len();
            let text = if finished {
                format!(
                    "Plan checklist step {step} marked complete. All {total} steps are complete, so plan mode has ended."
                )
            } else {
                let remaining = inner
                    .state
                    .items
                    .iter()
                    .filter(|item| !item.completed)
                    .map(|item| format!("- [ ] {}. {}", item.step, item.text))
                    .collect::<Vec<_>>();
                format!(
                    "Plan checklist step {step} marked complete. {}/{total} steps complete.\n\nRemaining steps:\n{}",
                    total - remaining.len(),
                    remaining.join("\n")
                )
            };
            let publish = changed || finished;
            (
                MarkDoneResult {
                    text,
                    step: Some(step),
                },
                publish.then(|| inner.state.clone()),
                inner.on_change.clone(),
            )
        };
        if let Some(state) = state {
            publish(callback, state);
        }
        result
    }

    /// Validates, reads, and asks for approval of a plan.
    ///
    /// User-correctable problems are returned as a normal tool message so the
    /// model can repair the same plan and resubmit.  An infrastructure error
    /// from the reviewer is returned as [`PlannerError`].
    pub fn submit(
        &self,
        cancellation: &agent::CancellationToken,
        input_path: &str,
    ) -> PlannerResult<SubmitResult> {
        Ok(match self.submit_plan(cancellation, input_path)? {
            Submission::Refused(text) => SubmitResult::message(text),
            Submission::Denied { feedback } => {
                SubmitResult::message(denied_plan_message(input_path.trim(), &feedback))
            }
            // Upstream's approved prompts (`packages/shared/prompts.ts`),
            // with the tool promise narrowed: executing keeps the session's
            // own tools.
            Submission::Approved { notes } => {
                let input_path = input_path.trim();
                let mut message = format!(
                    "Plan approved. Planning restrictions no longer apply: execute the plan in {input_path} now with the tools this session provides."
                );
                if !notes.is_empty() {
                    message.push_str("\n\n## Implementation Notes\n\nThe user approved your plan but added the following notes to consider during implementation:\n\n");
                    message.push_str(&notes);
                    message.push_str(
                        "\n\nProceed with implementation, incorporating these notes where applicable.",
                    );
                }
                message.push_str(&format!(
                    "\n\nCall {MARK_DONE_TOOL_NAME} with the step number immediately after completing each checklist step and before starting the next one. A [DONE:n] marker in your response is the fallback."
                ));
                SubmitResult::approved(message)
            }
        })
    }

    /// [`Self::submit`] for a caller that words the outcome itself: a coding
    /// agent GoshCoder runs has no Planner tools to be told about.
    pub fn submit_plan(
        &self,
        cancellation: &agent::CancellationToken,
        input_path: &str,
    ) -> PlannerResult<Submission> {
        // Models pad arguments; upstream trims `filePath` too.
        let input_path = input_path.trim();
        if self.state().phase != Phase::Planning {
            return Ok(Submission::refused(
                "Error: Not in Planner mode. Use /planner to enter planning mode first.",
            ));
        }
        if input_path.is_empty() {
            return Ok(Submission::refused(format!(
                "Error: {SUBMIT_TOOL_NAME} requires a filePath argument pointing to your markdown plan file (e.g. \"PLAN.md\" or \"plans/auth.md\")."
            )));
        }
        let root = self.root();
        let Some(relative) = relative_plan_path(&root, input_path) else {
            return Ok(Submission::refused(format!(
                "Error: plan file must be a markdown file (.md or .mdx) inside the workspace. Rejected: {input_path}"
            )));
        };
        let content = match read_plan_file(&root, &relative) {
            Ok(content) => content,
            Err(PlannerError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(Submission::refused(format!(
                    "Error: {input_path} does not exist. Write your plan with the write tool first, then call {SUBMIT_TOOL_NAME} again."
                )));
            }
            Err(error) => {
                return Ok(Submission::refused(format!(
                    "Error: {input_path} cannot be read as a regular plan file: {error}"
                )));
            }
        };
        if String::from_utf8_lossy(&content).trim().is_empty() {
            return Ok(Submission::refused(format!(
                "Error: {input_path} is empty. Write your plan first, then call {SUBMIT_TOOL_NAME} again."
            )));
        }
        let markdown = String::from_utf8_lossy(&content).into_owned();
        let items = parse_checklist(&markdown);
        if items.is_empty() {
            return Ok(Submission::refused(
                "Error: the plan must contain at least one markdown checklist item using '- [ ]'.",
            ));
        }

        let reviewer = lock(&self.inner).reviewer.clone();
        let decision = if let Some(reviewer) = reviewer {
            let request = ReviewRequest::new(
                format!("Review plan: {}", input_basename(input_path)),
                markdown.clone(),
            );
            match self.review_while_planning(cancellation, reviewer.as_ref(), &request, &relative) {
                Ok(decision) => decision,
                Err(ReviewError::Cancelled) if self.state().phase != Phase::Planning => {
                    return Ok(Submission::refused(
                        "Planning ended while the plan was under review, so the review was closed and the plan was not approved. Do not implement it; the user will re-enable plan mode if they want to continue planning.",
                    ));
                }
                Err(ReviewError::Cancelled) => {
                    return Ok(Submission::refused(
                        "Plan review was cancelled. The plan was not approved; resubmit to review again.",
                    ));
                }
                Err(error) => return Err(PlannerError::Review(error)),
            }
        } else {
            Decision {
                approved: true,
                feedback: String::new(),
            }
        };

        if !decision.approved {
            let feedback = if decision.feedback.trim().is_empty() {
                "Plan rejected. Please revise it.".to_owned()
            } else {
                decision.feedback.trim().to_owned()
            };
            return Ok(Submission::Denied { feedback });
        }

        // The reviewer approved the text read before the review opened. An
        // edit made while the tab was open was never reviewed, so it must not
        // be executed under this approval (upstream 236e71edf; 184335497 makes
        // a line-ending-only difference no edit).
        if self.has_reviewer() {
            let current = read_plan_file(&root, &relative).ok();
            if !current.is_some_and(|current| same_plan_text(&current, &content)) {
                return Ok(Submission::refused(format!(
                    "{input_path} changed while it was under review, so the approval does not cover the current file and was not applied. Planning continues: call {SUBMIT_TOOL_NAME} again with the same path so the reviewer sees the current version."
                )));
            }
        }

        let (state, callback) = {
            let mut inner = lock(&self.inner);
            // The review can outlast planning: `/planner` may have toggled
            // the phase while the browser tab was open, and an approval must
            // not then start execution behind the user's back.
            if inner.state.phase != Phase::Planning {
                return Ok(Submission::refused(
                    "Error: Not in Planner mode. Planning ended while the plan was under review, so it was not approved; enter Planner mode and resubmit.",
                ));
            }
            inner.state = State {
                phase: Phase::Executing,
                plan_path: portable_input_path(input_path),
                items,
                plan_hash: hash_plan(&content),
            };
            inner.after_transition(&Phase::Planning);
            (inner.state.clone(), inner.on_change.clone())
        };
        publish(callback, state);

        Ok(Submission::Approved {
            notes: decision.feedback.trim().to_owned(),
        })
    }

    fn has_reviewer(&self) -> bool {
        lock(&self.inner).reviewer.is_some()
    }

    /// Runs one plan review that ends when the agent turn is aborted or when
    /// planning ends, whichever comes first, and records what the reviewer
    /// saw for the change view of the next submission of the same file.
    fn review_while_planning(
        &self,
        cancellation: &agent::CancellationToken,
        reviewer: &dyn Reviewer,
        request: &ReviewRequest,
        plan: &Path,
    ) -> Result<Decision, ReviewError> {
        let review = agent::CancellationToken::default();
        let (id, previous) = {
            let mut inner = lock(&self.inner);
            if inner.state.phase != Phase::Planning {
                return Err(ReviewError::Cancelled);
            }
            inner.next_review += 1;
            let id = inner.next_review;
            inner.review = Some((id, review.clone()));
            let previous = inner.reviewed_plans.get(plan).cloned().unwrap_or_default();
            (id, previous)
        };
        // The reviewer takes one token; this watcher forwards the turn's
        // cancellation to the review's own token until the review returns.
        let (finished, watcher) = mpsc::channel::<()>();
        let turn = cancellation.clone();
        let forwarded = review.clone();
        thread::spawn(move || {
            loop {
                if turn.is_cancelled() {
                    forwarded.cancel();
                    return;
                }
                if watcher.recv_timeout(Duration::from_millis(20))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    return;
                }
            }
        });
        let outcome = reviewer.review_version(&review, request, &previous);
        drop(finished);
        let mut inner = lock(&self.inner);
        if inner
            .review
            .as_ref()
            .is_some_and(|(current, _)| *current == id)
        {
            inner.review = None;
        }
        if outcome.is_ok() {
            inner
                .reviewed_plans
                .insert(plan.to_path_buf(), request.markdown.clone());
        }
        outcome
    }

    /// Returns true only for a Markdown plan inside the canonical workspace.
    #[must_use]
    pub fn is_plan_path_allowed(&self, input_path: &str) -> bool {
        let root = self.root();
        relative_plan_path(&root, input_path).is_some()
    }

    /// Reads a plan through the same bounded, no-symlink gate used by submit
    /// and restored-state rehydration.
    pub fn read_plan(&self, input_path: &str) -> PlannerResult<Vec<u8>> {
        let root = self.root();
        let relative =
            relative_plan_path(&root, input_path).ok_or(PlannerError::InvalidPlanPath)?;
        read_plan_file(&root, &relative)
    }

    /// Extracts `[DONE:n]` markers from text and marks matching approved-plan
    /// tasks complete.  Finishing all tasks returns the phase to idle while
    /// retaining the plan record.
    pub fn track_text(&self, text: &str) -> usize {
        let markers = done_markers(text);
        if markers.is_empty() {
            return 0;
        }
        let (changed, state, callback) = {
            let mut inner = lock(&self.inner);
            // Markers only count against a plan being executed; the record an
            // idle planner keeps is history, as upstream's `agent_end` only
            // tracks while executing.
            if inner.state.phase != Phase::Executing {
                return 0;
            }
            let mut changed = 0;
            for step in markers {
                for item in &mut inner.state.items {
                    if item.step == step && !item.completed {
                        item.completed = true;
                        changed += 1;
                    }
                }
            }
            let mut finished = false;
            if !inner.state.items.is_empty() {
                let complete = inner.state.items.iter().all(|item| item.completed);
                if complete {
                    inner.state.phase = Phase::Idle;
                    inner.after_transition(&Phase::Executing);
                    finished = true;
                }
            }
            let state = (changed > 0 || finished).then(|| inner.state.clone());
            let callback = (changed > 0 || finished)
                .then(|| inner.on_change.clone())
                .flatten();
            (changed, state, callback)
        };
        if let Some(state) = state {
            publish(callback, state);
        }
        changed
    }

    /// Collects text blocks from an existing Rust LLM assistant message and
    /// delegates to [`Self::track_text`].
    pub fn track_assistant(&self, message: &llm::AssistantMessage) -> usize {
        let text = message
            .content
            .iter()
            .filter_map(|block| match block {
                llm::ContentBlock::Text(content) => Some(content.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        self.track_text(&text)
    }

    /// Short status text suitable for a Ratatui sidebar or footer.
    #[must_use]
    pub fn status_line(&self) -> String {
        let state = self.state();
        match state.phase {
            Phase::Planning => "Planner: planning".to_owned(),
            Phase::Executing => {
                let completed = state.items.iter().filter(|item| item.completed).count();
                format!("Planner: executing {completed}/{}", state.items.len())
            }
            Phase::Idle | Phase::Unknown(_) => "Planner: idle".to_owned(),
        }
    }

    /// Replaces the current state with one saved by another process on the
    /// same workspace.
    ///
    /// An executing plan's checklist is re-read from the plan file exactly as
    /// on construction.  The change callback is deliberately not invoked: the
    /// state already exists in the shared store, and writing it back would
    /// make two windows overwrite each other's file in turn.
    pub fn adopt_state(&self, state: State) {
        let (state, invalid_phase) = known_or_idle(state);
        let needs_rehydrate = state.phase == Phase::Executing && !state.plan_path.is_empty();
        let before = {
            let mut inner = lock(&self.inner);
            std::mem::replace(&mut inner.state, state).phase
        };
        if let Some(phase) = invalid_phase {
            self.warn(format!(
                "ignoring an unrecognized shared Planner phase {phase:?}; now idle"
            ));
        }
        if needs_rehydrate {
            self.rehydrate_checklist();
        }
        // Another window's toggle ends or starts plan mode here too: a review
        // this window has open is closed, and the idle prompt says so.
        lock(&self.inner).after_transition(&before);
    }

    fn set_phase(&self, phase: Phase) {
        let (state, callback) = {
            let mut inner = lock(&self.inner);
            let before = std::mem::replace(&mut inner.state.phase, phase);
            inner.after_transition(&before);
            (inner.state.clone(), inner.on_change.clone())
        };
        publish(callback, state);
    }

    fn warn(&self, message: String) {
        let callback = lock(&self.inner).warn.clone();
        if let Some(callback) = callback {
            callback(message);
        }
    }

    // Re-read a saved plan and only merge positional completion when its
    // content hash agrees.  Otherwise a reordered task could accidentally be
    // marked complete merely because it occupies an old step number.
    fn rehydrate_checklist(&self) {
        let (path, expected_hash, old_items) = {
            let inner = lock(&self.inner);
            (
                inner.state.plan_path.clone(),
                inner.state.plan_hash.clone(),
                inner.state.items.clone(),
            )
        };
        let content = match self.read_plan(&path) {
            Ok(content) => content,
            Err(error) => {
                lock(&self.inner).state = State::default();
                self.warn(format!(
                    "the plan {path} can no longer be read ({error}); Planner is starting idle"
                ));
                return;
            }
        };
        let actual_hash = hash_plan(&content);
        let mut fresh = parse_checklist(&String::from_utf8_lossy(&content));
        // Progress belongs to the approved steps, not to the file's bytes: a
        // line-ending conversion, an edit outside the checklist, or a box
        // ticked in the file keeps it, while a changed step list does not
        // (upstream `sameChecklistSteps`, `apps/pi-extension/index.ts`).
        let unchanged = expected_hash.is_empty()
            || expected_hash == actual_hash
            || same_checklist_steps(&old_items, &fresh);
        if !unchanged {
            {
                let mut inner = lock(&self.inner);
                inner.state.items = fresh;
                inner.state.plan_hash = actual_hash;
            }
            self.warn(format!(
                "{path} changed since this plan was approved; its checklist progress was reset rather than guessed at"
            ));
            return;
        }
        let completed: BTreeMap<usize, bool> = old_items
            .into_iter()
            .map(|item| (item.step, item.completed))
            .collect();
        for item in &mut fresh {
            item.completed |= completed.get(&item.step).copied().unwrap_or(false);
        }
        let mut inner = lock(&self.inner);
        inner.state.items = fresh;
        inner.state.plan_hash = actual_hash;
    }
}

/// JSON schema used by [`Manager::tool`].
#[must_use]
pub fn submit_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "filePath": {
                "type": "string",
                "description": "Markdown plan path relative to the workspace"
            }
        },
        "required": ["filePath"]
    })
}

/// Parses unchecked and checked Markdown checklist lines.  Steps are
/// intentionally positional, matching the original planner behavior.
#[must_use]
pub fn parse_checklist(content: &str) -> Vec<ChecklistItem> {
    let mut items = Vec::new();
    for line in content.replace("\r\n", "\n").split('\n') {
        let Some((completed, text)) = parse_checklist_line(line) else {
            continue;
        };
        items.push(ChecklistItem {
            step: items.len() + 1,
            text: text.to_owned(),
            completed,
        });
    }
    items
}

/// SHA-256 identity of the exact source bytes used to derive a checklist.
#[must_use]
pub fn hash_plan(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut result, "{byte:02x}");
    }
    result
}

fn parse_checklist_line(line: &str) -> Option<(bool, &str)> {
    let bytes = line.as_bytes();
    let mut cursor = match bytes.first().copied()? {
        b'-' | b'*' | b'+' => 1,
        byte if byte.is_ascii_digit() => {
            let digits = bytes
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digits == bytes.len() || !matches!(bytes[digits], b'.' | b')') {
                return None;
            }
            digits + 1
        }
        _ => return None,
    };
    while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'[') || bytes.get(cursor + 2) != Some(&b']') {
        return None;
    }
    let completed = match bytes.get(cursor + 1).copied() {
        Some(b' ') => false,
        Some(b'x' | b'X') => true,
        _ => return None,
    };
    cursor += 3;
    if !bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let text = line[cursor..].trim();
    (!text.is_empty()).then_some((completed, text))
}

/// The executing framing for one approved plan, in the shape of upstream's
/// `phases.executing.instructions` (`apps/pi-extension/plannotator.json`).
/// It is rendered once per plan identity (see `ManagerInner::prompt_suffix`):
/// the checklist is a snapshot from when execution started, and progress
/// after that arrives in `planner_mark_done` results.
fn executing_framing(state: &State) -> String {
    let total = state.items.len();
    let completed = state.items.iter().filter(|item| item.completed).count();
    let checklist = state
        .items
        .iter()
        .map(|item| {
            let mark = if item.completed { 'x' } else { ' ' };
            format!("- [{mark}] {}. {}", item.step, item.text)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\n\n[PLANNER - EXECUTING PLAN]\nThe planning phase is over: the plan has been approved and planning-phase restrictions no longer apply. This supersedes every earlier Planner instruction in this conversation, including the planning-phase rules. Execute the approved plan from {} with the tools this session provides.\n\nChecklist when execution started ({completed}/{total} complete):\n{checklist}\n\nExecute each remaining step in order. Call {MARK_DONE_TOOL_NAME} immediately after each completed step and before the next step; its result lists the steps that remain. A [DONE:n] marker in your response, where n is the step number, remains a fallback for interrupted executions.",
        state.plan_path
    )
}

/// Whether `name` stays available while planning; see [`PLANNING_TOOLS`].
#[must_use]
pub fn is_planning_tool(name: &str) -> bool {
    PLANNING_TOOLS.contains(&name)
}

/// JSON schema used by [`Manager::mark_done_tool`].
#[must_use]
pub fn mark_done_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "step": {
                "type": "integer",
                "minimum": 1,
                "description": "One-based number of the completed plan checklist step."
            }
        },
        "required": ["step"]
    })
}

/// Accepts a whole step number, including the `2.0` some providers send for
/// an integer argument.
fn plan_step_number(value: &Value) -> Option<usize> {
    if let Some(step) = value.as_u64() {
        return usize::try_from(step).ok();
    }
    let step = value.as_f64()?;
    (step >= 1.0 && step.fract() == 0.0 && step <= u32::MAX as f64).then_some(step as usize)
}

/// Same steps in the same order, completion aside.
fn same_checklist_steps(old: &[ChecklistItem], fresh: &[ChecklistItem]) -> bool {
    old.len() == fresh.len()
        && old
            .iter()
            .zip(fresh)
            .all(|(old, fresh)| old.step == fresh.step && old.text == fresh.text)
}

/// Plan bytes that differ only in line endings are the same plan.
fn same_plan_text(left: &[u8], right: &[u8]) -> bool {
    let normalize = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    left == right || normalize(left) == normalize(right)
}

/// The denial sent back to the agent: upstream's `DEFAULT_PLAN_DENIED_PROMPT`
/// with `buildPlanFileRule` (`packages/shared/prompts.ts`).
fn denied_plan_message(plan_path: &str, feedback: &str) -> String {
    format!(
        "YOUR PLAN WAS NOT APPROVED.\n\nYou MUST revise the plan to address ALL of the feedback below before calling {SUBMIT_TOOL_NAME} again.\n\nRules:\n- Your plan is saved at: {plan_path}\n  You can edit this file to make targeted changes, then pass its path to {SUBMIT_TOOL_NAME}.\n- Do not resubmit the same plan unchanged.\n- Do NOT change the plan title (first # heading) unless the user explicitly asks you to.\n\n{feedback}"
    )
}

fn done_markers(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    let mut cursor = 0;
    while cursor + 7 <= bytes.len() {
        if bytes[cursor] != b'[' || !bytes[cursor..cursor + 6].eq_ignore_ascii_case(b"[DONE:") {
            cursor += 1;
            continue;
        }
        let digits_start = cursor + 6;
        let mut end = digits_start;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end > digits_start && bytes.get(end) == Some(&b']') {
            if let Ok(step) = std::str::from_utf8(&bytes[digits_start..end])
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or(())
            {
                result.push(step);
            }
            cursor = end + 1;
        } else {
            cursor += 1;
        }
    }
    result
}

fn relative_plan_path(root: &Path, input_path: &str) -> Option<PathBuf> {
    if input_path.is_empty() {
        return None;
    }
    let source = Path::new(input_path);
    let target = if is_rooted_path(input_path) {
        // A Windows-rooted spelling on Unix is not an actual absolute path,
        // but accepting it as a literal filename would make the gate
        // platform-dependent.
        if !source.is_absolute() {
            return None;
        }
        let normalized = normalize_absolute(source)?;
        canonical_ancestor_path(&normalized).unwrap_or(normalized)
    } else {
        normalize_absolute(&root.join(source))?
    };
    let relative = target.strip_prefix(root).ok()?.to_path_buf();
    if relative.as_os_str().is_empty() {
        return None;
    }
    relative
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("mdx")
        })
        .then_some(relative)
}

/// Reports rooted path spellings on all platforms, including a Windows drive
/// spelling supplied to a Unix host.
#[must_use]
pub fn is_rooted_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    Path::new(path).is_absolute()
        || matches!(bytes.first(), Some(b'/' | b'\\'))
        || (bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic())
}

fn normalize_absolute(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !normalized.has_root() {
                    return None;
                }
            }
            Component::Normal(value) => normalized.push(value),
        }
    }
    normalized.is_absolute().then_some(normalized)
}

/// Canonicalizes the longest existing prefix of a lexically normalized
/// absolute path and re-appends the rest. The workspace root is stored
/// canonical, so a rooted input has to be compared in the same spelling:
/// macOS reaches `/private/tmp` through the `/tmp` symlink and Windows
/// canonical paths carry a `\\?\` prefix, and neither survives a lexical
/// `strip_prefix` against the root.
fn canonical_ancestor_path(path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut trailing = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            return Some(trailing.iter().rev().fold(canonical, |mut resolved, name| {
                resolved.push(name);
                resolved
            }));
        }
        trailing.push(existing.file_name()?.to_owned());
        existing = existing.parent()?;
    }
}

fn read_plan_file(root: &Path, relative: &Path) -> PlannerResult<Vec<u8>> {
    let path = checked_regular_plan_path(root, relative)?;
    let mut file = File::open(&path).map_err(|source| PlannerError::Io {
        action: "open plan",
        path: path.clone(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| PlannerError::Io {
        action: "inspect plan",
        path: path.clone(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(PlannerError::NotRegularPlan { path });
    }
    let mut content = Vec::with_capacity(MAX_PLAN_BYTES.min(64 * 1024));
    Read::by_ref(&mut file)
        .take((MAX_PLAN_BYTES + 1) as u64)
        .read_to_end(&mut content)
        .map_err(|source| PlannerError::Io {
            action: "read plan",
            path: path.clone(),
            source,
        })?;
    if content.len() > MAX_PLAN_BYTES {
        return Err(PlannerError::PlanTooLarge {
            limit: MAX_PLAN_BYTES,
        });
    }
    Ok(content)
}

fn checked_regular_plan_path(root: &Path, relative: &Path) -> PlannerResult<PathBuf> {
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(PlannerError::InvalidPlanPath);
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current).map_err(|source| PlannerError::Io {
            action: "inspect plan",
            path: current.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink()
            || (components.peek().is_some() && !metadata.is_dir())
            || (components.peek().is_none() && !metadata.is_file())
        {
            return Err(PlannerError::NotRegularPlan { path: current });
        }
    }
    Ok(current)
}

fn input_basename(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or(path)
        .to_owned()
}

fn portable_input_path(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

fn publish(callback: Option<StateCallback>, state: State) {
    if let Some(callback) = callback {
        callback(state);
    }
}

/// Replaces a phase this build does not understand with idle, returning the
/// rejected spelling so the caller can warn about it.
fn known_or_idle(state: State) -> (State, Option<String>) {
    if state.phase.is_known() {
        (state, None)
    } else {
        (State::default(), Some(state.phase.as_str().to_owned()))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// A line category shared by browser and future Ratatui review surfaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewLineKind {
    Paragraph,
    Fence,
    Code,
    DiffAdd,
    DiffRemove,
    DiffHunk,
    Heading(u8),
    Task { completed: bool },
    Bullet,
    Numbered,
    Quote,
    Blank,
}

impl ReviewLineKind {
    fn css_class(self) -> String {
        match self {
            Self::Paragraph => "paragraph".to_owned(),
            Self::Fence => "fence".to_owned(),
            Self::Code => "code".to_owned(),
            Self::DiffAdd => "diff-add".to_owned(),
            Self::DiffRemove => "diff-remove".to_owned(),
            Self::DiffHunk => "diff-hunk".to_owned(),
            Self::Heading(level) => format!("heading-{level}"),
            Self::Task { completed: false } => "task".to_owned(),
            Self::Task { completed: true } => "task-done".to_owned(),
            Self::Bullet => "bullet".to_owned(),
            Self::Numbered => "numbered".to_owned(),
            Self::Quote => "quote".to_owned(),
            Self::Blank => "blank".to_owned(),
        }
    }
}

/// One source line prepared for an interactive review surface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewLine {
    pub number: usize,
    pub text: String,
    pub display: String,
    pub kind: ReviewLineKind,
    /// Indentation expressed in two-space review levels, capped at eight.
    pub indent: u8,
}

/// A heading used by a review table of contents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewHeading {
    pub number: usize,
    pub level: u8,
    pub text: String,
}

/// Render-neutral representation of a Markdown document under review.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReviewDocument {
    pub lines: Vec<ReviewLine>,
    pub headings: Vec<ReviewHeading>,
}

/// Classifies Markdown in the same conservative way used by the former
/// browser review page.  In particular, `#include` remains ordinary code-like
/// text instead of becoming a heading.
#[must_use]
pub fn prepare_review_document(markdown: &str) -> ReviewDocument {
    let normalized = markdown.replace("\r\n", "\n");
    let mut document = ReviewDocument::default();
    let mut in_code = false;
    let mut diff_code = false;
    for (index, text) in normalized.split('\n').enumerate() {
        let trimmed = text.trim();
        let mut line = ReviewLine {
            number: index + 1,
            text: text.to_owned(),
            display: text.to_owned(),
            kind: ReviewLineKind::Paragraph,
            indent: review_indent(text),
        };
        // Every line of a diff begins with its own mark, so only a fence at
        // the very start of one ends it: ` ```rust` is a line of the file.
        let fence = if diff_code {
            text.strip_prefix("```")
        } else {
            trimmed.strip_prefix("```")
        };
        if let Some(language) = fence {
            if !in_code {
                in_code = true;
                diff_code = language.trim().eq_ignore_ascii_case("diff");
            } else {
                in_code = false;
                diff_code = false;
            }
            line.kind = ReviewLineKind::Fence;
        } else if in_code {
            line.kind = if diff_code && text.starts_with('+') && !text.starts_with("+++") {
                ReviewLineKind::DiffAdd
            } else if diff_code && text.starts_with('-') && !text.starts_with("---") {
                ReviewLineKind::DiffRemove
            } else if diff_code && text.starts_with("@@") {
                ReviewLineKind::DiffHunk
            } else {
                ReviewLineKind::Code
            };
        } else if let Some((heading, level)) = parse_review_heading(trimmed) {
            line.kind = ReviewLineKind::Heading(level);
            line.display = heading.to_owned();
            document.headings.push(ReviewHeading {
                number: line.number,
                level,
                text: heading.to_owned(),
            });
        } else if let Some((display, completed)) = parse_review_task(trimmed) {
            line.kind = ReviewLineKind::Task { completed };
            line.display = display.to_owned();
        } else if let Some(display) = parse_bullet(trimmed) {
            line.kind = ReviewLineKind::Bullet;
            line.display = display.to_owned();
        } else if let Some((marker, body)) = parse_review_numbered(trimmed) {
            line.kind = ReviewLineKind::Numbered;
            line.display = format!("{marker} {body}");
        } else if let Some(quote) = trimmed.strip_prefix("> ") {
            line.kind = ReviewLineKind::Quote;
            line.display = quote.trim().to_owned();
        } else if trimmed.is_empty() {
            line.kind = ReviewLineKind::Blank;
        }
        document.lines.push(line);
    }
    document
}

fn parse_review_heading(trimmed: &str) -> Option<(&str, u8)> {
    let level = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level)
        || !trimmed
            .as_bytes()
            .get(level)
            .is_some_and(u8::is_ascii_whitespace)
    {
        return None;
    }
    Some((trimmed[level..].trim(), level as u8))
}

fn parse_review_task(trimmed: &str) -> Option<(&str, bool)> {
    for prefix in ["- [x] ", "- [X] ", "* [x] ", "* [X] ", "+ [x] ", "+ [X] "] {
        if let Some(display) = trimmed.strip_prefix(prefix) {
            return Some((display.trim(), true));
        }
    }
    for prefix in ["- [ ] ", "* [ ] ", "+ [ ] "] {
        if let Some(display) = trimmed.strip_prefix(prefix) {
            return Some((display.trim(), false));
        }
    }
    let (_, body) = parse_review_numbered(trimmed)?;
    let body = body.strip_prefix('[')?;
    let bytes = body.as_bytes();
    let mark = *bytes.first()?;
    if !matches!(mark, b' ' | b'x' | b'X')
        || bytes.get(1) != Some(&b']')
        || !bytes.get(2).is_some_and(u8::is_ascii_whitespace)
    {
        return None;
    }
    let display = body[3..].trim();
    (!display.is_empty()).then_some((display, mark != b' '))
}

fn parse_bullet(trimmed: &str) -> Option<&str> {
    ["- ", "* ", "+ "]
        .into_iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
        .map(str::trim)
}

fn parse_review_numbered(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed
        .as_bytes()
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 || digits >= trimmed.len() || !matches!(trimmed.as_bytes()[digits], b'.' | b')')
    {
        return None;
    }
    let after_marker = &trimmed[digits + 1..];
    if !after_marker.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let body = after_marker.trim();
    (!body.is_empty()).then_some((&trimmed[..digits + 1], body))
}

fn review_indent(text: &str) -> u8 {
    let width: usize = text
        .chars()
        .take_while(|character| *character == ' ' || *character == '\t')
        .map(|character| if character == '\t' { 4 } else { 1 })
        .sum();
    (width / 2).min(8) as u8
}

/// A line-specific review comment.  Ratatui and browser frontends can build
/// these independently, then use [`build_annotation_feedback`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Annotation {
    pub line: usize,
    pub quote: String,
    pub comment: String,
}

/// Compiles annotations, overall notes, and a direct Markdown edit into the
/// feedback text sent back to the agent.
#[must_use]
pub fn build_annotation_feedback(
    annotations: &[Annotation],
    overall_notes: &str,
    edited_markdown: Option<&str>,
    original_markdown: &str,
) -> String {
    let mut chunks = Vec::new();
    for annotation in annotations {
        let comment = annotation.comment.trim();
        if comment.is_empty() {
            continue;
        }
        chunks.push(format!(
            "- Line {} (\"{}\"): {}",
            annotation.line,
            truncate_characters(annotation.quote.trim(), 120),
            comment
        ));
    }
    if !overall_notes.trim().is_empty() {
        chunks.push(format!("## Overall notes\n\n{}", overall_notes.trim()));
    }
    if let Some(edited) = edited_markdown.filter(|edited| *edited != original_markdown) {
        chunks.push(format!(
            "## Direct edits\n\nThe reviewer edited the plan directly. Apply this complete revised Markdown:\n\n~~~markdown\n{edited}\n~~~"
        ));
    }
    if chunks.is_empty() {
        String::new()
    } else {
        format!("## Planner review\n\n{}", chunks.join("\n\n"))
    }
}

/// What a slash-command review looked at, which decides how its feedback is
/// framed for the agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewKind {
    /// `/planner-review`: a diff of code changes.
    Code,
    /// `/planner-annotate` and `/planner-last`: a document or a response.
    Annotation,
}

/// Builds the next user-facing agent prompt from a human review decision,
/// following upstream's review and annotate outcomes
/// (`apps/pi-extension/review-outcome.ts`, `annotate-outcome.ts`,
/// `packages/shared/prompts.ts`).
///
/// A decision without feedback, approved or not, starts no agent turn: there
/// is nothing for the agent to act on, and the caller only notifies. Code
/// findings are framed as unverified input to discuss before any edit, and
/// notes on an approval as non-blocking guidance.
#[must_use]
pub fn review_feedback_prompt(
    kind: ReviewKind,
    subject: &str,
    decision: &Decision,
) -> Option<String> {
    let feedback = decision.feedback.trim();
    if feedback.is_empty() {
        return None;
    }
    Some(match (kind, decision.approved) {
        (ReviewKind::Code, true) => format!(
            "# Code Review — Approved with Notes\n\nCode review of {subject} completed — the changes are approved. The notes below are non-blocking guidance, not a request for another revision.\n\n{feedback}\n\nDo not revise or reopen the reviewed changes solely because of these notes unless the user explicitly requests it. Carry them into subsequent work where applicable."
        ),
        (ReviewKind::Code, false) => format!(
            "# Code Review\n\nThe reviewer requested changes to {subject}:\n\n{feedback}{REVIEW_DENIED_SUFFIX}"
        ),
        (ReviewKind::Annotation, true) => format!(
            "# Approved with Notes\n\n{subject} is approved. The notes below are non-blocking guidance, not a request for another revision.\n\n{feedback}\n\nDo not revise or reopen it solely because of these notes unless the user explicitly requests it. Carry the notes into subsequent work where applicable."
        ),
        (ReviewKind::Annotation, false) => format!(
            "# Annotations\n\nThe reviewer annotated {subject}:\n\n{feedback}\n\nPlease address the annotation feedback above."
        ),
    })
}

/// Builds a browser/Ratatui review request for a bounded git diff.
pub fn diff_review_request(diff: &str) -> CollectionResult<ReviewRequest> {
    if diff.trim().is_empty() {
        return Err(CollectionError::NoText);
    }
    if diff.len() > MAX_REVIEW_DIFF_BYTES {
        return Err(CollectionError::TooLarge {
            limit: MAX_REVIEW_DIFF_BYTES,
        });
    }
    Ok(ReviewRequest::new(
        "Review code changes",
        format!("```diff\n{diff}\n```"),
    ))
}

fn truncate_characters(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}

/// Callback used to open a browser.  A closure can implement this trait,
/// making a browser review deterministic in tests and in alternate hosts.
pub trait BrowserOpener: Send + Sync {
    fn open(&self, target: &str) -> io::Result<()>;
}

impl<F> BrowserOpener for F
where
    F: Fn(&str) -> io::Result<()> + Send + Sync,
{
    fn open(&self, target: &str) -> io::Result<()> {
        self(target)
    }
}

pub type BrowserOpenCallback = Arc<dyn BrowserOpener>;
pub type ReviewNoticeCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

/// Dependency-free local browser reviewer.
///
/// The browser process is only a convenience.  Even if it cannot launch, the
/// review URL is sent to `notify` and the caller can still open it manually.
#[derive(Clone)]
pub struct BrowserReviewer {
    /// A loopback IP literal or `localhost`; empty selects `127.0.0.1`.
    pub host: String,
    /// Optional injected browser launcher.
    pub open_browser: Option<BrowserOpenCallback>,
    /// Optional status delivery hook for a terminal or Ratatui notice area.
    pub notify: Option<ReviewNoticeCallback>,
    /// How often cancellation is checked while waiting for a connection.
    pub poll_interval: Duration,
}

impl Default for BrowserReviewer {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            open_browser: None,
            notify: None,
            poll_interval: Duration::from_millis(25),
        }
    }
}

impl BrowserReviewer {
    /// Opens a first-version review.
    pub fn review(
        &self,
        cancellation: &agent::CancellationToken,
        title: impl AsRef<str>,
        markdown: impl AsRef<str>,
    ) -> Result<Decision, ReviewError> {
        self.review_inner(cancellation, title.as_ref(), markdown.as_ref(), "")
    }

    /// Opens a review with a prior denied plan available as a change view.
    pub fn review_version(
        &self,
        cancellation: &agent::CancellationToken,
        title: impl AsRef<str>,
        markdown: impl AsRef<str>,
        previous: impl AsRef<str>,
    ) -> Result<Decision, ReviewError> {
        self.review_inner(
            cancellation,
            title.as_ref(),
            markdown.as_ref(),
            previous.as_ref(),
        )
    }

    fn review_inner(
        &self,
        cancellation: &agent::CancellationToken,
        title: &str,
        markdown: &str,
        previous: &str,
    ) -> Result<Decision, ReviewError> {
        if cancellation.is_cancelled() {
            return Err(ReviewError::Cancelled);
        }
        let host = if self.host.trim().is_empty() {
            "127.0.0.1"
        } else {
            self.host.trim()
        };
        validate_review_host(host)?;
        let listener = TcpListener::bind((host, 0))
            .map_err(|error| ReviewError::Failed(format!("bind review server: {error}")))?;
        let address = listener
            .local_addr()
            .map_err(|error| ReviewError::Failed(format!("inspect review server: {error}")))?;
        if !address.ip().is_loopback() {
            return Err(ReviewError::Failed(
                "review server did not bind to a loopback address".to_owned(),
            ));
        }
        listener
            .set_nonblocking(true)
            .map_err(|error| ReviewError::Failed(format!("configure review server: {error}")))?;

        let token = generate_review_token();
        let session = ReviewSession {
            address,
            token: &token,
            title,
            markdown,
            previous,
        };
        let review_url = format!("http://{address}/");
        let opener_result = match &self.open_browser {
            Some(opener) => opener.open(&review_url),
            None => open_system_browser(&review_url),
        };
        if let Some(notify) = &self.notify {
            match opener_result {
                // The notice is shown as "Planner: …"; the indented line
                // is how the interface marks a link to stand out.
                Ok(()) => notify(format!("review opened in the browser:\n    {review_url}")),
                Err(error) => notify(format!(
                    "could not open a browser ({error}). Open this URL to continue the review:\n    {review_url}"
                )),
            }
        }

        let interval = self.poll_interval.max(Duration::from_millis(1));
        loop {
            if cancellation.is_cancelled() {
                return Err(ReviewError::Cancelled);
            }
            match listener.accept() {
                Ok((mut stream, peer)) => {
                    if !peer.ip().is_loopback() {
                        let _ = write_plain_response(&mut stream, 421, "unexpected peer");
                        continue;
                    }
                    // A socket that cannot be configured is dropped, not
                    // fatal: the browser retries and the review keeps waiting.
                    if configure_review_stream(&stream).is_err() {
                        continue;
                    }
                    let deadline = Instant::now() + REVIEW_CONNECTION_DEADLINE;
                    if let Some(decision) =
                        serve_review_connection(&mut stream, &session, cancellation, deadline)?
                    {
                        return Ok(decision);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(interval),
                // A peer that vanished between connect and accept must not
                // end a review that another tab can still complete.
                Err(error) if accept_error_is_transient(error.kind()) => {}
                Err(error) => {
                    return Err(ReviewError::Failed(format!(
                        "accept review connection: {error}"
                    )));
                }
            }
        }
    }
}

impl Reviewer for BrowserReviewer {
    fn review(
        &self,
        cancellation: &agent::CancellationToken,
        request: &ReviewRequest,
    ) -> Result<Decision, ReviewError> {
        self.review(cancellation, &request.title, &request.markdown)
    }

    fn review_version(
        &self,
        cancellation: &agent::CancellationToken,
        request: &ReviewRequest,
        previous: &str,
    ) -> Result<Decision, ReviewError> {
        self.review_version(cancellation, &request.title, &request.markdown, previous)
    }
}

fn validate_review_host(host: &str) -> Result<(), ReviewError> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }
    match host.parse::<IpAddr>() {
        Ok(address) if address.is_loopback() => Ok(()),
        _ => Err(ReviewError::Failed(format!(
            "review server host must be loopback, got {host:?}"
        ))),
    }
}

/// Builds the CSRF token for one review. OS entropy is mixed with several
/// UUIDv7 values through a digest, so the token neither depends on a random
/// number crate nor exposes a UUID's guessable timestamp bits.
fn generate_review_token() -> String {
    let mut digest = Sha256::new();
    digest.update(b"goshcoder/plannotator/review-token");
    digest.update(os_entropy());
    for _ in 0..8 {
        digest.update(Uuid::now_v7().as_bytes());
    }
    let digest = digest.finalize();
    let mut token = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut token, "{byte:02x}");
    }
    token
}

#[cfg(unix)]
fn os_entropy() -> [u8; 32] {
    let mut bytes = [0_u8; 32];
    // A short or failed read leaves zeros behind; the UUIDs still make the
    // digest unpredictable enough for a loopback-only token.
    if let Ok(mut source) = File::open("/dev/urandom") {
        let _ = source.read_exact(&mut bytes);
    }
    bytes
}

#[cfg(not(unix))]
fn os_entropy() -> [u8; 32] {
    [0_u8; 32]
}

fn open_system_browser(target: &str) -> io::Result<()> {
    let parsed =
        Url::parse(target).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open non-http URL",
        ));
    }
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler").arg(target);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(target);
        command
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(target);
        command
    };
    spawn_detached(&mut command).map(|_| ())
}

/// Starts a helper whose output nobody reads and whose exit nobody waits
/// for. Inherited stdio would let it write over the terminal UI or block on
/// its stdin, and a child nobody waits for stays a zombie for the life of
/// the session. Returns the child's process id.
fn spawn_detached(command: &mut Command) -> io::Result<u32> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let id = child.id();
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(id)
}

/// Everything one review connection needs to answer a request.
struct ReviewSession<'a> {
    address: SocketAddr,
    token: &'a str,
    title: &'a str,
    markdown: &'a str,
    previous: &'a str,
}

/// Puts an accepted socket into the mode the request reader expects. The
/// listener polls in non-blocking mode, and BSD-derived kernels (macOS
/// included) hand that flag down to accepted sockets, where the first read
/// would fail with WouldBlock and the browser would be answered 400 before
/// it had sent a byte.
fn configure_review_stream(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(REVIEW_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(REVIEW_READ_TIMEOUT))
}

fn accept_error_is_transient(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    )
}

struct HttpRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn serve_review_connection(
    stream: &mut (impl Read + Write),
    session: &ReviewSession<'_>,
    cancellation: &agent::CancellationToken,
    deadline: Instant,
) -> Result<Option<Decision>, ReviewError> {
    let request = match read_http_request(stream, cancellation, deadline) {
        Ok(request) => request,
        Err(_) if cancellation.is_cancelled() => return Err(ReviewError::Cancelled),
        Err(error) => {
            let _ = write_plain_response(stream, 400, &format!("bad request: {error}"));
            return Ok(None);
        }
    };
    if !allowed_review_host(
        request.headers.get("host").map(String::as_str),
        session.address,
    ) {
        let _ = write_plain_response(stream, 421, "unexpected Host header");
        return Ok(None);
    }
    // The decision token already keeps a page on another site from forging a
    // decision it cannot read; refusing what the browser itself marks as
    // foreign is the same cheap second check every upstream server runs
    // before routing (`packages/shared/request-origin.ts`).
    if request.method != "GET"
        && !is_same_origin_or_no_origin(
            request.headers.get("origin").map(String::as_str),
            request
                .headers
                .get("host")
                .map(String::as_str)
                .unwrap_or_default(),
            request.headers.get("sec-fetch-site").map(String::as_str),
        )
    {
        let _ = write_plain_response(stream, 403, "cross-origin request refused");
        return Ok(None);
    }
    let path = request.target.split('?').next().unwrap_or_default();
    match (request.method.as_str(), path) {
        ("GET", "/") => {
            let page = render_review_page(
                session.title,
                session.markdown,
                session.previous,
                session.token,
            );
            // A browser that gives up mid-page simply reloads; the review
            // itself must go on.
            let _ = write_html_response(stream, 200, &page);
            Ok(None)
        }
        ("POST", "/api/decision") => {
            let Some(decision) = parse_form_decision(&request.body, session.token) else {
                let _ = write_plain_response(stream, 403, "invalid review decision");
                return Ok(None);
            };
            // The decision is what the user submitted. A tab closed before
            // the confirmation page arrives must not discard it, so the
            // response is best effort.
            let page = render_review_complete_page(decision.approved);
            let _ = write_html_response(stream, 200, &page);
            Ok(Some(decision))
        }
        ("POST", "/api/decision.json") => {
            let Some(decision) = parse_json_decision(&request.body, session.token) else {
                let _ = write_plain_response(stream, 403, "invalid review decision");
                return Ok(None);
            };
            let _ = write_empty_response(stream, 204);
            Ok(Some(decision))
        }
        ("GET", _) => {
            let _ = write_plain_response(stream, 404, "not found");
            Ok(None)
        }
        _ => {
            let _ = write_plain_response(stream, 405, "method not allowed");
            Ok(None)
        }
    }
}

/// One bounded socket read. Cancellation and the connection deadline are
/// rechecked before every read, and a read timeout only triggers that
/// recheck: browsers open speculative connections that sit idle before the
/// first request, and such a socket must not be answered 400 for silence.
fn read_review_chunk(
    stream: &mut impl Read,
    chunk: &mut [u8],
    cancellation: &agent::CancellationToken,
    deadline: Instant,
) -> io::Result<usize> {
    loop {
        if cancellation.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "review cancelled",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "review connection deadline passed",
            ));
        }
        match stream.read(chunk) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            result => return result,
        }
    }
}

fn read_http_request(
    stream: &mut impl Read,
    cancellation: &agent::CancellationToken,
    deadline: Instant,
) -> io::Result<HttpRequest> {
    let mut bytes = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = end + 4;
            if header_end > MAX_REVIEW_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request headers exceed the limit",
                ));
            }
            break header_end;
        }
        if bytes.len() >= MAX_REVIEW_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request headers exceed the limit",
            ));
        }
        let read = read_review_chunk(stream, &mut chunk, cancellation, deadline)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request ended before headers",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_REVIEW_HEADER_BYTES + MAX_REVIEW_DECISION_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request exceeds the limit",
            ));
        }
    };

    let header_text = std::str::from_utf8(&bytes[..header_end - 4])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "headers are not UTF-8"))?;
    let mut lines = header_text.split("\r\n");
    let first = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut request_line = first.split_whitespace();
    let method = request_line
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_owned();
    let target = request_line
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing target"))?
        .to_owned();
    if request_line.next().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing HTTP version",
        ));
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid request header"))?;
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| !value.is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chunked requests are not supported",
        ));
    }
    let content_length = headers
        .get("content-length")
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid content length"))
        })
        .transpose()?
        .unwrap_or(0);
    if content_length > MAX_REVIEW_DECISION_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decision body exceeds the limit",
        ));
    }
    let mut body = bytes[header_end..].to_vec();
    while body.len() < content_length {
        let read = read_review_chunk(stream, &mut chunk, cancellation, deadline)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request ended before its body",
            ));
        }
        body.extend_from_slice(&chunk[..read]);
        if body.len() > content_length {
            break;
        }
    }
    body.truncate(content_length);
    Ok(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

fn allowed_review_host(host: Option<&str>, expected: SocketAddr) -> bool {
    let Some(host) = host.map(str::trim).filter(|host| !host.is_empty()) else {
        return false;
    };
    if host == expected.to_string() {
        return true;
    }
    let Some((name, port)) = split_host_port(host) else {
        return false;
    };
    if port != expected.port() {
        return false;
    }
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Upstream's `isSameOriginOrNoOrigin` (`packages/shared/request-origin.ts`).
/// A request passes with no `Origin` (a non-browser client, which already
/// has the user's access), with an `Origin` naming the host it was sent to,
/// or when the browser marked it `Sec-Fetch-Site: same-origin`. It fails
/// whenever the browser marked it `cross-site` or `same-site` (another
/// localhost port is same-site), and for `Origin: null` (a sandboxed frame or
/// a `file:` page).
fn is_same_origin_or_no_origin(origin: Option<&str>, host: &str, fetch_site: Option<&str>) -> bool {
    let site = fetch_site.map(|site| site.trim().to_ascii_lowercase());
    if matches!(site.as_deref(), Some("cross-site" | "same-site")) {
        return false;
    }
    // The browser's own verdict comes before `Origin: null`: under a
    // `no-referrer` policy a browser sends `Origin: null` with the review
    // page's own form POST, and refusing that refused every decision.
    if site.as_deref() == Some("same-origin") {
        return true;
    }
    let Some(origin) = origin.map(str::trim).filter(|origin| !origin.is_empty()) else {
        return true;
    };
    if origin == "null" {
        return false;
    }
    let Ok(origin) = Url::parse(origin) else {
        return false;
    };
    let Some(name) = origin.host_str() else {
        return false;
    };
    let authority = match origin.port() {
        Some(port) => format!("{name}:{port}"),
        None => name.to_owned(),
    };
    authority.eq_ignore_ascii_case(host.trim())
}

fn split_host_port(value: &str) -> Option<(&str, u16)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (name, port) = rest.split_once("]:")?;
        return port.parse().ok().map(|port| (name, port));
    }
    let (name, port) = value.rsplit_once(':')?;
    (!name.contains(':'))
        .then(|| port.parse().ok().map(|port| (name, port)))
        .flatten()
}

fn parse_form_decision(body: &[u8], token: &str) -> Option<Decision> {
    let values: BTreeMap<String, String> = url::form_urlencoded::parse(body)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    (values.get("token")? == token).then(|| Decision {
        approved: values
            .get("action")
            .is_some_and(|action| action == "approve"),
        feedback: values
            .get("feedback")
            .map_or_else(String::new, |feedback| feedback.trim().to_owned()),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonDecision {
    token: String,
    approved: bool,
    #[serde(default)]
    feedback: String,
}

fn parse_json_decision(body: &[u8], token: &str) -> Option<Decision> {
    let payload: JsonDecision = serde_json::from_slice(body).ok()?;
    (payload.token == token).then(|| Decision {
        approved: payload.approved,
        feedback: payload.feedback.trim().to_owned(),
    })
}

fn write_review_headers(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    length: usize,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: same-origin\r\nContent-Security-Policy: default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'\r\nConnection: close\r\n\r\n",
        status,
        status_text(status)
    )
}

fn write_html_response(stream: &mut impl Write, status: u16, page: &str) -> io::Result<()> {
    write_review_headers(stream, status, "text/html; charset=utf-8", page.len())?;
    stream.write_all(page.as_bytes())
}

fn write_empty_response(stream: &mut impl Write, status: u16) -> io::Result<()> {
    write_review_headers(stream, status, "text/plain; charset=utf-8", 0)
}

fn write_plain_response(stream: &mut impl Write, status: u16, body: &str) -> io::Result<()> {
    write_review_headers(stream, status, "text/plain; charset=utf-8", body.len())?;
    stream.write_all(body.as_bytes())
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        421 => "Misdirected Request",
        _ => "Error",
    }
}

/// Renders the browser review page.  It is public so a Ratatui host can
/// snapshot-test or serve the same review surface without duplicating prompt
/// and annotation semantics.
#[must_use]
pub fn render_review_page(title: &str, markdown: &str, previous: &str, token: &str) -> String {
    let document = prepare_review_document(markdown);
    let mut page = String::with_capacity(markdown.len().saturating_mul(2).saturating_add(8192));
    page.push_str(REVIEW_PAGE_START);
    let _ = write!(
        &mut page,
        "<title>{} · Planner</title></head><body><header><strong>Planner</strong><span>{}</span><button id=\"theme\" type=\"button\">Theme</button><button type=\"submit\" form=\"decision-form\" name=\"action\" value=\"deny\">Feedback</button><button type=\"submit\" form=\"decision-form\" name=\"action\" value=\"approve\">Approve</button></header><form id=\"decision-form\" method=\"post\" action=\"/api/decision\"><input type=\"hidden\" name=\"token\" value=\"{}\"><input id=\"compiled-feedback\" type=\"hidden\" name=\"feedback\"><main><aside><h2>Contents</h2>",
        escape_html(title),
        escape_html(title),
        escape_html(token)
    );
    for heading in &document.headings {
        let _ = write!(
            &mut page,
            "<a href=\"#line-{}\" class=\"toc level-{}\">{}</a>",
            heading.number,
            heading.level,
            escape_html(&heading.text)
        );
    }
    page.push_str("</aside><section><div class=\"tools\"><button id=\"edit-mode\" type=\"button\">Edit</button><button id=\"copy-plan\" type=\"button\">Copy plan</button></div><article id=\"document\">");
    for line in &document.lines {
        let _ = write!(
            &mut page,
            "<button id=\"line-{}\" class=\"line {}\" style=\"--indent:{}\" data-line=\"{}\" data-text=\"{}\" type=\"button\"><span>{}</span>{}</button>",
            line.number,
            line.kind.css_class(),
            line.indent,
            line.number,
            escape_html(&line.text),
            line.number,
            escape_html(&line.display)
        );
    }
    page.push_str("</article><section id=\"editor-wrap\"><label for=\"direct-edit\">Edit plan Markdown</label><textarea id=\"direct-edit\" spellcheck=\"false\">");
    page.push_str(&escape_html(markdown));
    page.push_str("</textarea></section>");
    if !previous.trim().is_empty() {
        page.push_str("<details><summary>± Changes from previous submission</summary>");
        page.push_str(&render_line_diff(previous, markdown));
        page.push_str("</details>");
    }
    page.push_str("</section><aside class=\"comments\"><h2>Annotations</h2><div id=\"annotations\">Click a line to add feedback.</div><label for=\"overall-notes\">Overall implementation notes</label><textarea id=\"overall-notes\" placeholder=\"Optional guidance, questions, or approval notes…\"></textarea></aside></main></form>");
    page.push_str(REVIEW_PAGE_SCRIPT);
    page.push_str("</body></html>");
    page
}

fn render_review_complete_page(approved: bool) -> String {
    let heading = if approved {
        "Plan approved"
    } else {
        "Feedback sent"
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Planner</title></head><body><main><h1>{heading}</h1><p>GoshCoder received your review. You can safely close this tab.</p></main></body></html>"
    )
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Largest line-pair table the change view computes. A plan pair beyond it
/// (after the common head and tail are set aside) shows its differing middle
/// as one removal and one addition instead of an alignment.
const MAX_DIFF_CELLS: usize = 1_000_000;

/// The change view between two submissions of a plan. Lines are aligned by a
/// longest-common-subsequence diff, as upstream's `computePlanDiff` aligns
/// them with jsdiff's `diffLines` (`packages/ui/utils/planDiffEngine.ts`), so
/// a line inserted near the top reads as one addition rather than every
/// later line changing.
fn render_line_diff(previous: &str, current: &str) -> String {
    let previous = previous.replace("\r\n", "\n");
    let current = current.replace("\r\n", "\n");
    let old = previous.split('\n').collect::<Vec<_>>();
    let new = current.split('\n').collect::<Vec<_>>();
    let mut output = String::from("<div class=\"diff-view\">");
    let mut changed = false;
    for operation in line_diff(&old, &new) {
        let (class, sign, number, line) = match operation {
            LineDiff::Same => continue,
            LineDiff::Removed(index) => ("remove", '-', index + 1, old[index]),
            LineDiff::Added(index) => ("add", '+', index + 1, new[index]),
        };
        changed = true;
        let _ = write!(
            &mut output,
            "<div class=\"diff-row {class}\"><span>{sign}{number}</span>{}</div>",
            escape_html(line)
        );
    }
    if !changed {
        output.push_str("<div class=\"diff-row\">No line changes.</div>");
    }
    output.push_str("</div>");
    output
}

/// One step of a line diff; indexes point into the old or the new lines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LineDiff {
    Same,
    Removed(usize),
    Added(usize),
}

fn line_diff(old: &[&str], new: &[&str]) -> Vec<LineDiff> {
    let head = old
        .iter()
        .zip(new)
        .take_while(|(left, right)| left == right)
        .count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_middle = &old[head..old.len() - tail];
    let new_middle = &new[head..new.len() - tail];
    let mut operations = vec![LineDiff::Same; head];
    let rows = old_middle.len();
    let columns = new_middle.len();
    if rows.saturating_mul(columns) > MAX_DIFF_CELLS {
        operations.extend((head..head + rows).map(LineDiff::Removed));
        operations.extend((head..head + columns).map(LineDiff::Added));
    } else {
        // lengths[i][j] is the LCS length of old_middle[i..] and new_middle[j..].
        let width = columns + 1;
        let mut lengths = vec![0_u32; (rows + 1) * width];
        for i in (0..rows).rev() {
            for j in (0..columns).rev() {
                lengths[i * width + j] = if old_middle[i] == new_middle[j] {
                    lengths[(i + 1) * width + j + 1] + 1
                } else {
                    lengths[(i + 1) * width + j].max(lengths[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < rows || j < columns {
            if i < rows && j < columns && old_middle[i] == new_middle[j] {
                operations.push(LineDiff::Same);
                i += 1;
                j += 1;
            } else if i < rows
                && (j == columns || lengths[(i + 1) * width + j] >= lengths[i * width + j + 1])
            {
                // A replaced line reads as its removal, then its addition.
                operations.push(LineDiff::Removed(head + i));
                i += 1;
            } else {
                operations.push(LineDiff::Added(head + j));
                j += 1;
            }
        }
    }
    operations.extend(std::iter::repeat_n(LineDiff::Same, tail));
    operations
}

const REVIEW_PAGE_START: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><style>
:root{color-scheme:dark;--bg:#090b10;--panel:#111721;--line:#2a3444;--text:#eef1f7;--muted:#9aa6bb;--accent:#a99cff;--ok:#65d38a}:root.light{color-scheme:light;--bg:#f5f6f8;--panel:#fff;--line:#d3dae5;--text:#1c2230;--muted:#687184;--accent:#6957d9;--ok:#27844b}*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--text);font:14px system-ui,sans-serif}header{position:sticky;top:0;z-index:2;display:flex;align-items:center;gap:12px;padding:12px 18px;border-bottom:1px solid var(--line);background:var(--panel)}header span{color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}header button:nth-last-of-type(2){margin-left:auto}button,textarea{font:inherit}button{cursor:pointer;color:inherit;background:#1b2432;border:1px solid var(--line);border-radius:6px;padding:7px 10px}:root.light button{background:#f4f6fa}main{display:grid;grid-template-columns:210px minmax(0,1fr) 290px;min-height:calc(100vh - 57px)}aside{padding:16px;background:var(--panel);border-right:1px solid var(--line)}aside.comments{border-left:1px solid var(--line);border-right:0}h2{margin:0 0 12px;font-size:12px;color:var(--muted);letter-spacing:.08em;text-transform:uppercase}.toc{display:block;padding:5px;color:var(--muted);text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.level-2{padding-left:15px}.level-3,.level-4,.level-5,.level-6{padding-left:25px}section{min-width:0;padding:18px}.tools{display:flex;gap:8px;margin-bottom:14px}article{border:1px solid var(--line);border-radius:9px;background:var(--panel);overflow:hidden}.line{display:block;position:relative;width:100%;min-height:1.65em;padding:4px 12px 4px calc(42px + var(--indent) * 16px);border:0;border-radius:0;background:transparent;text-align:left;white-space:pre-wrap;overflow-wrap:anywhere}.line:hover,.line.selected{background:#a99cff1d}.line>span{position:absolute;left:8px;color:var(--muted);font:11px ui-monospace,monospace}.heading-1,.heading-2,.heading-3{font-weight:700;color:var(--accent)}.heading-1{font-size:23px}.heading-2{font-size:18px}.task:before{content:"☐";position:absolute;left:calc(21px + var(--indent) * 16px);color:var(--accent)}.task-done:before{content:"☑";position:absolute;left:calc(21px + var(--indent) * 16px);color:var(--ok)}.bullet:before{content:"•";position:absolute;left:calc(24px + var(--indent) * 16px);color:var(--accent)}.code,.diff-add,.diff-remove,.diff-hunk{background:#090d13;font-family:ui-monospace,monospace}.diff-add{color:#9be5b2}.diff-remove{color:#ffaaaa}.diff-hunk{color:#aaa0ef}.fence{display:none}.blank{height:12px}.comments textarea,#direct-edit{width:100%;min-height:100px;margin:7px 0 16px;padding:8px;border:1px solid var(--line);border-radius:6px;background:#090d13;color:var(--text)}:root.light .comments textarea,:root.light #direct-edit{background:#f8f9fc}#editor-wrap{display:none}#editor-wrap.open{display:block}#annotations{margin-bottom:16px;color:var(--muted);white-space:pre-wrap;line-height:1.5}details{margin-top:14px;border:1px solid var(--line);border-radius:7px;padding:9px}.diff-row{display:grid;grid-template-columns:42px 1fr;padding:2px 4px;white-space:pre-wrap;overflow-wrap:anywhere;font-family:ui-monospace,monospace}.diff-row.remove{background:#ef77771d;color:#ffaaaa}.diff-row.add{background:#65d38a1d;color:#9be5b2}@media(max-width:850px){main{grid-template-columns:1fr}main>aside:first-child{display:none}.comments{border-top:1px solid var(--line);border-left:0!important}}@media(max-width:560px){header{flex-wrap:wrap}header span{order:9;flex:1 0 100%}}
</style>"#;

const REVIEW_PAGE_SCRIPT: &str = r#"<script>
(()=>{const form=document.querySelector('#decision-form'),editor=document.querySelector('#direct-edit'),original=editor.defaultValue,annotations=[],view=document.querySelector('#annotations'),hidden=document.querySelector('#compiled-feedback');function esc(v){return String(v||'').trim()}function render(){document.querySelectorAll('.line').forEach(x=>x.classList.remove('selected'));if(!annotations.length){view.textContent='Click a line to add feedback.';return}view.textContent=annotations.map(a=>{const line=document.querySelector('[data-line="'+a.line+'"]');if(line)line.classList.add('selected');return 'Line '+a.line+' ("'+a.text.trim().slice(0,120)+'"): '+a.comment}).join('\n\n')}document.querySelectorAll('.line').forEach(line=>line.addEventListener('click',()=>{const existing=annotations.find(a=>a.line===line.dataset.line),comment=prompt('Feedback for line '+line.dataset.line+':',existing?existing.comment:'');if(comment===null)return;if(existing)existing.comment=comment;else annotations.push({line:line.dataset.line,text:line.dataset.text||'',comment});render()}));function compile(){const chunks=annotations.filter(a=>esc(a.comment)).map(a=>'- Line '+a.line+' ("'+esc(a.text).slice(0,120)+'"): '+esc(a.comment)),notes=esc(document.querySelector('#overall-notes').value);if(notes)chunks.push('## Overall notes\n\n'+notes);if(editor.value!==original)chunks.push('## Direct edits\n\nThe reviewer edited the plan directly. Apply this complete revised Markdown:\n\n~~~markdown\n'+editor.value+'\n~~~');hidden.value=chunks.length?'## Planner review\n\n'+chunks.join('\n\n'):''}form.addEventListener('submit',event=>{compile();if(event.submitter&&event.submitter.value==='approve'&&editor.value!==original)event.submitter.value='deny'});document.querySelector('#edit-mode').addEventListener('click',()=>document.querySelector('#editor-wrap').classList.toggle('open'));document.querySelector('#copy-plan').addEventListener('click',()=>navigator.clipboard&&navigator.clipboard.writeText(editor.value));const theme=document.querySelector('#theme');try{if(localStorage.getItem('planner-theme')==='light')document.documentElement.classList.add('light');theme.addEventListener('click',()=>{document.documentElement.classList.toggle('light');localStorage.setItem('planner-theme',document.documentElement.classList.contains('light')?'light':'dark')})}catch(_){}render()})();
</script>"#;

/// Source from which a bounded annotation document was collected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextOrigin {
    File(PathBuf),
    Directory(PathBuf),
    Url(Url),
    AssistantMessage,
}

/// A ready-to-review document plus display names needed to turn its decision
/// into an agent follow-up prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectedText {
    pub review_title: String,
    pub feedback_subject: String,
    pub text: String,
    pub origin: TextOrigin,
    pub files: usize,
}

impl CollectedText {
    /// Constructs the prompt a reviewer should receive.
    #[must_use]
    pub fn review_request(&self) -> ReviewRequest {
        ReviewRequest::new(&self.review_title, &self.text)
    }
}

/// Response abstraction used by [`UrlTextFetcher`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UrlTextResponse {
    pub status: u16,
    pub final_url: Url,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Injectable bounded HTTP implementation for URL annotations.
pub trait UrlTextFetcher: Send + Sync {
    fn fetch(&self, url: &Url, max_bytes: usize) -> Result<UrlTextResponse, CollectionError>;
}

/// `reqwest` implementation that follows only a small number of safe HTTP(S)
/// redirects and reads no more than the requested response budget.
#[derive(Clone)]
pub struct ReqwestUrlFetcher {
    client: reqwest::blocking::Client,
}

impl ReqwestUrlFetcher {
    pub fn new(timeout: Duration) -> CollectionResult<Self> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() > 5 {
                    attempt.error("too many annotation redirects")
                } else if safe_redirect_url(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("unsafe annotation redirect")
                }
            }))
            .build()
            .map_err(|error| CollectionError::Fetch(error.to_string()))?;
        Ok(Self { client })
    }
}

impl UrlTextFetcher for ReqwestUrlFetcher {
    fn fetch(&self, url: &Url, max_bytes: usize) -> Result<UrlTextResponse, CollectionError> {
        let mut response = self
            .client
            .get(url.as_str())
            .send()
            .map_err(|error| CollectionError::Fetch(error.to_string()))?;
        let status = response.status().as_u16();
        let final_url = response.url().clone();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::with_capacity(max_bytes.min(64 * 1024));
        response
            .by_ref()
            .take(max_bytes.saturating_add(1) as u64)
            .read_to_end(&mut body)
            .map_err(|error| CollectionError::Fetch(error.to_string()))?;
        if body.len() > max_bytes {
            return Err(CollectionError::TooLarge { limit: max_bytes });
        }
        Ok(UrlTextResponse {
            status,
            final_url,
            content_type,
            body,
        })
    }
}

/// URL safety policy for annotation.  Direct private IPs and `localhost` are
/// refused by default.  Hostnames can still be subject to DNS rebinding, so a
/// production embedding should additionally enforce its normal egress policy
/// in the supplied [`UrlTextFetcher`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UrlFetchPolicy {
    pub allow_private_networks: bool,
    pub max_url_bytes: usize,
}

impl Default for UrlFetchPolicy {
    fn default() -> Self {
        Self {
            allow_private_networks: false,
            max_url_bytes: 8 * 1024,
        }
    }
}

/// Boundaries for local directory collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectionOptions {
    pub max_bytes: usize,
    pub max_files: usize,
    pub max_entries: usize,
    pub url_policy: UrlFetchPolicy,
}

impl Default for CollectionOptions {
    fn default() -> Self {
        Self {
            max_bytes: MAX_ANNOTATION_BYTES,
            max_files: 10_000,
            max_entries: 100_000,
            url_policy: UrlFetchPolicy::default(),
        }
    }
}

/// Errors from bounded file, folder, URL, and assistant-response collection.
#[derive(Debug)]
pub enum CollectionError {
    EmptyTarget,
    InvalidUrl(String),
    UnsafePath(String),
    NotRegularFile(PathBuf),
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    TooLarge {
        limit: usize,
    },
    TooManyFiles {
        limit: usize,
    },
    TooManyEntries {
        limit: usize,
    },
    NoAnnotatableText,
    NoAssistantResponse,
    NoText,
    HttpStatus {
        url: String,
        status: u16,
    },
    Fetch(String),
}

impl fmt::Display for CollectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTarget => formatter.write_str("annotation target is empty"),
            Self::InvalidUrl(reason) => write!(formatter, "invalid annotation URL: {reason}"),
            Self::UnsafePath(path) => write!(formatter, "annotation path is unsafe: {path}"),
            Self::NotRegularFile(path) => {
                write!(formatter, "{} is not a regular file", path.display())
            }
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "{action} {}: {source}", path.display()),
            Self::TooLarge { limit } => write!(
                formatter,
                "content exceeds the {limit}-byte annotation limit"
            ),
            Self::TooManyFiles { limit } => write!(
                formatter,
                "annotation folder exceeds the {limit}-file limit"
            ),
            Self::TooManyEntries { limit } => {
                write!(
                    formatter,
                    "annotation folder exceeds the {limit}-entry limit"
                )
            }
            Self::NoAnnotatableText => formatter.write_str("folder has no annotatable text files"),
            Self::NoAssistantResponse => formatter.write_str("no assistant response found"),
            Self::NoText => formatter.write_str("there are no changes to review"),
            Self::HttpStatus { url, status } => write!(formatter, "fetch {url}: status {status}"),
            Self::Fetch(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CollectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub type CollectionResult<T> = Result<T, CollectionError>;

/// Safe, bounded collector backing `/planner-annotate`-style integrations.
///
/// Local inputs are confined to the canonical workspace and symlinks are
/// refused.  As with the existing Rust workspace tools, standard-library
/// path checks cannot make this race-free against a malicious concurrent
/// process replacing a checked component.
#[derive(Clone)]
pub struct TextCollector {
    root: PathBuf,
    fetcher: Arc<dyn UrlTextFetcher>,
    options: CollectionOptions,
}

impl TextCollector {
    /// Constructs a collector with the crate's existing blocking HTTP client.
    pub fn new(root: impl AsRef<Path>) -> CollectionResult<Self> {
        let fetcher = Arc::new(ReqwestUrlFetcher::new(Duration::from_secs(30))?);
        Self::with_fetcher(root, fetcher)
    }

    /// Constructs a collector with an injectable URL transport.
    pub fn with_fetcher(
        root: impl AsRef<Path>,
        fetcher: Arc<dyn UrlTextFetcher>,
    ) -> CollectionResult<Self> {
        let requested = root.as_ref();
        let root = crate::tools::canonicalize(requested).map_err(|source| CollectionError::Io {
            action: "resolve workspace",
            path: requested.to_path_buf(),
            source,
        })?;
        if !fs::metadata(&root)
            .map_err(|source| CollectionError::Io {
                action: "inspect workspace",
                path: root.clone(),
                source,
            })?
            .is_dir()
        {
            return Err(CollectionError::UnsafePath(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        Ok(Self {
            root,
            fetcher,
            options: CollectionOptions::default(),
        })
    }

    /// Replaces collection limits and URL policy.
    #[must_use]
    pub fn with_options(mut self, options: CollectionOptions) -> Self {
        self.options = options;
        self
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Collects a local file/folder or HTTP(S) URL into one bounded document.
    pub fn collect(&self, target: &str) -> CollectionResult<CollectedText> {
        let target = target.trim();
        if target.is_empty() {
            return Err(CollectionError::EmptyTarget);
        }
        if target.starts_with("http://") || target.starts_with("https://") {
            return self.collect_url(target);
        }
        if target.contains("://") {
            return Err(CollectionError::InvalidUrl(
                "only http:// and https:// URLs are supported".to_owned(),
            ));
        }
        self.collect_path(target)
    }

    fn collect_url(&self, target: &str) -> CollectionResult<CollectedText> {
        let url =
            Url::parse(target).map_err(|error| CollectionError::InvalidUrl(error.to_string()))?;
        validate_annotation_url(&url, &self.options.url_policy)?;
        let limit = self.options.max_bytes.max(1);
        let response = self.fetcher.fetch(&url, limit)?;
        validate_annotation_url(&response.final_url, &self.options.url_policy)?;
        if !(200..300).contains(&response.status) {
            return Err(CollectionError::HttpStatus {
                url: response.final_url.to_string(),
                status: response.status,
            });
        }
        if response.body.len() > limit {
            return Err(CollectionError::TooLarge { limit });
        }
        Ok(CollectedText {
            review_title: format!("Annotate {url}"),
            feedback_subject: url.to_string(),
            text: String::from_utf8_lossy(&response.body).into_owned(),
            origin: TextOrigin::Url(response.final_url),
            files: 1,
        })
    }

    fn collect_path(&self, input: &str) -> CollectionResult<CollectedText> {
        let (path, metadata) = self.confined_existing_path(input)?;
        if metadata.is_dir() {
            let mut budget = DirectoryBudget::default();
            self.collect_directory(&path, &path, &mut budget)?;
            if budget.files == 0 {
                return Err(CollectionError::NoAnnotatableText);
            }
            let title = format!("Annotate {}", display_basename(&path));
            return Ok(CollectedText {
                review_title: title,
                feedback_subject: display_path(&path),
                text: String::from_utf8_lossy(&budget.bytes).into_owned(),
                origin: TextOrigin::Directory(path),
                files: budget.files,
            });
        }
        if !metadata.is_file() {
            return Err(CollectionError::NotRegularFile(path));
        }
        let bytes = read_collection_file(&path, self.options.max_bytes.max(1))?;
        Ok(CollectedText {
            review_title: format!("Annotate {}", display_basename(&path)),
            feedback_subject: display_path(&path),
            text: String::from_utf8_lossy(&bytes).into_owned(),
            origin: TextOrigin::File(path),
            files: 1,
        })
    }

    fn confined_existing_path(&self, input: &str) -> CollectionResult<(PathBuf, fs::Metadata)> {
        let source = Path::new(input);
        let target = if is_rooted_path(input) {
            if !source.is_absolute() {
                return Err(CollectionError::UnsafePath(input.to_owned()));
            }
            let normalized = normalize_absolute(source)
                .ok_or_else(|| CollectionError::UnsafePath(input.to_owned()))?;
            canonical_ancestor_path(&normalized).unwrap_or(normalized)
        } else {
            normalize_absolute(&self.root.join(source))
                .ok_or_else(|| CollectionError::UnsafePath(input.to_owned()))?
        };
        let relative = target
            .strip_prefix(&self.root)
            .map_err(|_| CollectionError::UnsafePath(input.to_owned()))?;
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(CollectionError::UnsafePath(input.to_owned()));
            };
            current.push(name);
            let metadata =
                fs::symlink_metadata(&current).map_err(|source| CollectionError::Io {
                    action: "inspect annotation path",
                    path: current.clone(),
                    source,
                })?;
            if metadata.file_type().is_symlink() {
                return Err(CollectionError::UnsafePath(display_path(&current)));
            }
        }
        let metadata = fs::symlink_metadata(&target).map_err(|source| CollectionError::Io {
            action: "inspect annotation path",
            path: target.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(CollectionError::UnsafePath(display_path(&target)));
        }
        Ok((target, metadata))
    }

    fn collect_directory(
        &self,
        base: &Path,
        directory: &Path,
        budget: &mut DirectoryBudget,
    ) -> CollectionResult<()> {
        let mut entries = fs::read_dir(directory)
            .map_err(|source| CollectionError::Io {
                action: "read annotation directory",
                path: directory.to_path_buf(),
                source,
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| CollectionError::Io {
                action: "read annotation directory",
                path: directory.to_path_buf(),
                source,
            })?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            budget.entries += 1;
            if budget.entries > self.options.max_entries.max(1) {
                return Err(CollectionError::TooManyEntries {
                    limit: self.options.max_entries.max(1),
                });
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|source| CollectionError::Io {
                action: "inspect annotation path",
                path: path.clone(),
                source,
            })?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if ignored_annotation_directory(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                self.collect_directory(base, &path, budget)?;
                continue;
            }
            if !metadata.is_file() || !annotatable_extension(&path) {
                continue;
            }
            if budget.files >= self.options.max_files.max(1) {
                return Err(CollectionError::TooManyFiles {
                    limit: self.options.max_files.max(1),
                });
            }
            let relative = path
                .strip_prefix(base)
                .map_err(|_| CollectionError::UnsafePath(display_path(&path)))?;
            let heading = format!("\n\n## {}\n\n", display_path(relative));
            let limit = self.options.max_bytes.max(1);
            if budget.bytes.len().saturating_add(heading.len()) > limit {
                return Err(CollectionError::TooLarge { limit });
            }
            let remaining = limit - budget.bytes.len() - heading.len();
            let bytes = read_collection_file(&path, remaining)?;
            budget.bytes.extend_from_slice(heading.as_bytes());
            budget.bytes.extend_from_slice(&bytes);
            budget.files += 1;
        }
        Ok(())
    }
}

#[derive(Default)]
struct DirectoryBudget {
    bytes: Vec<u8>,
    files: usize,
    entries: usize,
}

fn validate_annotation_url(url: &Url, policy: &UrlFetchPolicy) -> CollectionResult<()> {
    if url.as_str().len() > policy.max_url_bytes.max(1) {
        return Err(CollectionError::InvalidUrl(
            "URL exceeds the length limit".to_owned(),
        ));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CollectionError::InvalidUrl(
            "only http:// and https:// URLs are supported".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CollectionError::InvalidUrl(
            "URLs with embedded credentials are not allowed".to_owned(),
        ));
    }
    let Some(host) = url.host() else {
        return Err(CollectionError::InvalidUrl("URL has no host".to_owned()));
    };
    if !policy.allow_private_networks && host_is_private(host) {
        return Err(CollectionError::InvalidUrl(
            "private or loopback URL hosts are not allowed".to_owned(),
        ));
    }
    Ok(())
}

fn safe_redirect_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host().is_some_and(|host| !host_is_private(host))
}

fn host_is_private(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            domain.eq_ignore_ascii_case("localhost")
                || domain.to_ascii_lowercase().ends_with(".localhost")
        }
        Host::Ipv4(address) => private_ipv4(address),
        Host::Ipv6(address) => private_ipv6(address),
    }
}

fn private_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_unspecified()
        || address.is_multicast()
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
}

fn private_ipv6(address: Ipv6Addr) -> bool {
    address.is_loopback()
        || address.is_unspecified()
        || address.is_multicast()
        || address.is_unicast_link_local()
        || (address.segments()[0] & 0xfe00 == 0xfc00)
        || address.to_ipv4_mapped().is_some_and(private_ipv4)
}

fn read_collection_file(path: &Path, limit: usize) -> CollectionResult<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(|source| CollectionError::Io {
        action: "inspect annotation file",
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(CollectionError::NotRegularFile(path.to_path_buf()));
    }
    let mut file = File::open(path).map_err(|source| CollectionError::Io {
        action: "open annotation file",
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::with_capacity(limit.min(64 * 1024));
    Read::by_ref(&mut file)
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|source| CollectionError::Io {
            action: "read annotation file",
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > limit {
        return Err(CollectionError::TooLarge { limit });
    }
    Ok(bytes)
}

fn ignored_annotation_directory(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "vendor" | "dist" | "build" | ".venv")
}

fn annotatable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "mdx" | "txt" | "html" | "htm"
            )
        })
}

fn display_basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Collects the most recent non-empty assistant response for
/// `/planner-last`-style integrations.
pub fn collect_last_assistant_response(
    messages: &[llm::Message],
) -> CollectionResult<CollectedText> {
    for message in messages.iter().rev() {
        let llm::Message::Assistant(message) = message else {
            continue;
        };
        let text = assistant_block_summary(&message.content);
        if text.trim().is_empty() {
            continue;
        }
        if text.len() > MAX_ANNOTATION_BYTES {
            return Err(CollectionError::TooLarge {
                limit: MAX_ANNOTATION_BYTES,
            });
        }
        return Ok(CollectedText {
            review_title: "Annotate last assistant response".to_owned(),
            feedback_subject: "the previous assistant response".to_owned(),
            text,
            origin: TextOrigin::AssistantMessage,
            files: 0,
        });
    }
    Err(CollectionError::NoAssistantResponse)
}

fn assistant_block_summary(blocks: &[llm::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            llm::ContentBlock::Text(content) if !content.text.trim().is_empty() => {
                Some(content.text.clone())
            }
            llm::ContentBlock::Thinking(_) => Some("[thinking]".to_owned()),
            llm::ContentBlock::ToolCall(call) => Some(format!("[{}]", call.name)),
            llm::ContentBlock::Image(_) => Some("[image]".to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs,
        net::TcpStream,
        path::PathBuf,
        process,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    static SCRATCH_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "goshcoder-plannotator-{}-{nonce}-{}",
                process::id(),
                SCRATCH_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create scratch");
            Self(path)
        }

        fn write(&self, relative: &str, content: impl AsRef<[u8]>) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(path, content).expect("write fixture");
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct ReviewerStub {
        decision: Decision,
        error: Option<ReviewError>,
    }

    impl Reviewer for ReviewerStub {
        fn review(
            &self,
            _: &agent::CancellationToken,
            _: &ReviewRequest,
        ) -> Result<Decision, ReviewError> {
            self.error
                .clone()
                .map_or_else(|| Ok(self.decision.clone()), Err)
        }
    }

    struct VersionedReviewerStub {
        decisions: Mutex<Vec<Decision>>,
        previous: Mutex<Vec<String>>,
    }

    impl Reviewer for VersionedReviewerStub {
        fn review(
            &self,
            _: &agent::CancellationToken,
            _: &ReviewRequest,
        ) -> Result<Decision, ReviewError> {
            Err(ReviewError::Failed(
                "expected versioned review call".to_owned(),
            ))
        }

        fn review_version(
            &self,
            _: &agent::CancellationToken,
            _: &ReviewRequest,
            previous: &str,
        ) -> Result<Decision, ReviewError> {
            lock(&self.previous).push(previous.to_owned());
            Ok(lock(&self.decisions).remove(0))
        }
    }

    #[derive(Clone)]
    struct FakeFetcher {
        response: Result<UrlTextResponse, String>,
        calls: Arc<AtomicUsize>,
    }

    impl UrlTextFetcher for FakeFetcher {
        fn fetch(&self, _: &Url, _: usize) -> Result<UrlTextResponse, CollectionError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.response.clone().map_err(CollectionError::Fetch)
        }
    }

    fn manager(root: &Scratch, reviewer: Option<Arc<dyn Reviewer>>) -> Manager {
        Manager::new(&root.0, reviewer, Options::default()).expect("create manager")
    }

    fn approved_plan(manager: &Manager, path: &str) {
        manager.enter();
        let result = manager
            .submit(&agent::CancellationToken::default(), path)
            .expect("submit plan");
        assert!(result.approved, "{result:?}");
    }

    fn tool_call(name: &str, path: Option<&str>) -> llm::ToolCall {
        let mut arguments = BTreeMap::new();
        if let Some(path) = path {
            arguments.insert("path".to_owned(), Value::String(path.to_owned()));
        }
        llm::ToolCall {
            id: "call".to_owned(),
            name: name.to_owned(),
            arguments,
            thought_signature: String::new(),
            namespace: String::new(),
        }
    }

    fn assistant(text: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            content: vec![llm::ContentBlock::text(text)],
            ..llm::AssistantMessage::default()
        }
    }

    #[test]
    fn numbered_tasks_are_read_by_their_mark() {
        assert_eq!(parse_review_task("1. [x] Do it"), Some(("Do it", true)));
        assert_eq!(parse_review_task("2. [ ] Later"), Some(("Later", false)));
        assert_eq!(parse_review_task("3. [ax] text"), None);
    }

    #[test]
    fn checklist_parser_accepts_numbered_and_plus_items() {
        let items = parse_checklist("1. [ ] First\n+ [x] Second\n- [ ] Third");
        assert_eq!(
            items,
            vec![
                ChecklistItem {
                    step: 1,
                    text: "First".to_owned(),
                    completed: false
                },
                ChecklistItem {
                    step: 2,
                    text: "Second".to_owned(),
                    completed: true
                },
                ChecklistItem {
                    step: 3,
                    text: "Third".to_owned(),
                    completed: false
                }
            ]
        );
    }

    #[test]
    fn checklist_parser_requires_a_real_line_item() {
        assert!(parse_checklist("  - [ ] indented\n- [q] invalid").is_empty());
        assert_eq!(parse_checklist("-[ ] allowed by the Go grammar").len(), 1);
    }

    #[test]
    fn review_document_keeps_headings_numbered_sections_and_c_includes() {
        let document = prepare_review_document(
            "# Plan\n#include <stdio.h>\n\n1. First section\n- [x] done\n- [ ] open\n",
        );
        assert_eq!(document.headings.len(), 1);
        assert_eq!(document.headings[0].text, "Plan");
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.display == "#include <stdio.h>"
                    && line.kind == ReviewLineKind::Paragraph)
        );
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.kind == ReviewLineKind::Numbered)
        );
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.kind == ReviewLineKind::Task { completed: true })
        );
    }

    #[test]
    fn review_document_indents_nested_sections_and_marks_diff_lines() {
        let document = prepare_review_document(
            "# Plan\n- Parent\n  - Nested child\n    1. Deep numbered\n```diff\n+added\n-removed\n@@ hunk\n```\n",
        );
        assert_eq!(document.lines[1].kind, ReviewLineKind::Bullet);
        assert_eq!(document.lines[1].indent, 0);
        assert_eq!(document.lines[2].kind, ReviewLineKind::Bullet);
        assert_eq!(document.lines[2].indent, 1);
        assert_eq!(document.lines[3].kind, ReviewLineKind::Numbered);
        assert_eq!(document.lines[3].indent, 2);
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.kind == ReviewLineKind::DiffAdd)
        );
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.kind == ReviewLineKind::DiffRemove)
        );
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.kind == ReviewLineKind::DiffHunk)
        );
    }

    #[test]
    fn approved_plan_tracks_done_markers_and_returns_idle() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] First\n* [x] Second\n- [ ] Third\n");
        let planner = manager(&root, None);
        approved_plan(&planner, "PLAN.md");
        assert_eq!(
            planner.track_assistant(&assistant("done [DONE:1] and [done:3]")),
            2
        );
        let state = planner.state();
        assert_eq!(state.phase, Phase::Idle);
        assert!(state.items.iter().all(|item| item.completed));
        assert_eq!(planner.track_text("[DONE:1] [DONE:999]"), 0);
    }

    #[test]
    fn planning_write_gate_matches_tool_contract() {
        let root = Scratch::new();
        let planner = manager(&root, None);
        planner.enter();

        assert_eq!(
            planner.before_tool_call(&tool_call("write", Some("plans/a.md"))),
            None
        );
        assert!(
            planner
                .before_tool_call(&tool_call("bash", None))
                .is_some_and(|result| result.block)
        );
        assert!(
            planner
                .before_tool_call(&tool_call("edit", Some("main.rs")))
                .is_some_and(|result| result.block)
        );
        assert!(
            planner
                .before_tool_call(&tool_call("write", None))
                .is_some_and(|result| result.block)
        );
        assert!(!planner.is_plan_path_allowed("../escape.md"));
        assert!(!planner.is_plan_path_allowed("/tmp/escape.md"));
        assert!(!planner.is_plan_path_allowed("PLAN.txt"));
    }

    #[test]
    fn plan_path_gate_is_platform_independent() {
        let root = Scratch::new();
        let planner = manager(&root, None);
        for path in [
            "/plans/a.md",
            "\\plans\\a.md",
            "C:\\plans\\a.md",
            "c:/plans/a.md",
            "\\\\server\\share\\a.md",
            "../escape.md",
        ] {
            assert!(
                !planner.is_plan_path_allowed(path),
                "{path:?} unexpectedly allowed"
            );
        }
        for path in ["PLAN.md", "plans/a.md", "docs/design.mdx"] {
            assert!(planner.is_plan_path_allowed(path), "{path:?} was blocked");
        }
        let absolute_inside = root.0.join("PLAN.md");
        assert!(planner.is_plan_path_allowed(&absolute_inside.to_string_lossy()));
    }

    #[test]
    fn submit_denied_then_approved_preserves_planning_until_approval() {
        let root = Scratch::new();
        root.write("PLAN.md", "# Plan\n- [ ] Implement\n- [ ] Test\n");
        let planner = manager(
            &root,
            Some(Arc::new(ReviewerStub {
                decision: Decision {
                    approved: false,
                    feedback: "add rollback".to_owned(),
                },
                error: None,
            })),
        );
        planner.enter();
        let denied = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("deny result");
        assert!(!denied.approved);
        assert!(denied.text.contains("YOUR PLAN WAS NOT APPROVED."));
        assert!(denied.text.contains("add rollback"));
        assert_eq!(planner.state().phase, Phase::Planning);

        planner.set_reviewer(Some(Arc::new(ReviewerStub {
            decision: Decision {
                approved: true,
                feedback: "keep commits small".to_owned(),
            },
            error: None,
        })));
        let approved = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("approved result");
        assert!(approved.approved);
        assert!(approved.text.contains("keep commits small"));
        let state = planner.state();
        assert_eq!(state.phase, Phase::Executing);
        assert_eq!(state.items.len(), 2);
    }

    #[test]
    fn submit_requires_a_non_empty_checklist_and_planning_phase() {
        let root = Scratch::new();
        root.write("PLAN.md", "# Plan\nJust do it.\n");
        let planner = manager(&root, None);
        let idle = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("idle tool response");
        assert!(idle.text.contains("Not in Planner"));
        planner.enter();
        let missing = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("checklist error");
        assert!(missing.text.contains("checklist"));
        assert_eq!(planner.state().phase, Phase::Planning);
        root.write("empty.md", " \n");
        assert!(
            planner
                .submit(&agent::CancellationToken::default(), "empty.md")
                .expect("empty response")
                .text
                .contains("empty")
        );
    }

    #[test]
    fn submit_rejects_plans_over_the_fixed_byte_limit() {
        let root = Scratch::new();
        let mut plan = vec![b' '; MAX_PLAN_BYTES + 1];
        let prefix = b"- [ ] work\n";
        plan[..prefix.len()].copy_from_slice(prefix);
        root.write("PLAN.md", plan);
        let planner = manager(&root, None);
        planner.enter();
        let response = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("model-facing size rejection");
        assert!(
            response
                .text
                .contains(&format!("plan exceeds {MAX_PLAN_BYTES} bytes"))
        );
        assert_eq!(planner.state().phase, Phase::Planning);
    }

    #[cfg(unix)]
    #[test]
    fn submit_rejects_a_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = Scratch::new();
        let outside = Scratch::new();
        outside.write("outside.md", "- [ ] Exfiltrate");
        symlink(outside.0.join("outside.md"), root.0.join("PLAN.md")).expect("make symlink");
        let planner = manager(&root, None);
        planner.enter();
        let result = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("model-facing rejection");
        assert!(result.text.contains("cannot be read"));
        assert!(result.text.contains("not a regular file"));
    }

    #[test]
    fn adopted_state_rehydrates_its_checklist_without_publishing_a_change() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] one\n- [ ] two\n");
        let changes = Arc::new(Mutex::new(Vec::new()));
        let capture = changes.clone();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let warned = warnings.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: None,
                on_change: Some(Arc::new(move |state| lock(&capture).push(state))),
                warn: Some(Arc::new(move |message| lock(&warned).push(message))),
            },
        )
        .expect("manager");
        let content = fs::read(root.0.join("PLAN.md")).expect("read plan");

        planner.adopt_state(State {
            phase: Phase::Executing,
            plan_path: "PLAN.md".to_owned(),
            items: vec![ChecklistItem {
                step: 1,
                text: "one".to_owned(),
                completed: true,
            }],
            plan_hash: hash_plan(&content),
        });
        let state = planner.state();
        assert_eq!(state.phase, Phase::Executing);
        assert_eq!(state.items.len(), 2);
        assert!(state.items[0].completed);
        assert!(!state.items[1].completed);
        assert!(lock(&changes).is_empty());
        assert!(lock(&warnings).is_empty());

        planner.adopt_state(State {
            phase: Phase::Unknown("future".to_owned()),
            ..State::default()
        });
        assert_eq!(planner.state(), State::default());
        assert!(lock(&changes).is_empty());
        assert!(lock(&warnings)[0].contains("future"));
    }

    #[test]
    fn unknown_saved_phase_recovers_to_idle_with_a_warning() {
        let root = Scratch::new();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = warnings.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Unknown("nonsense".to_owned()),
                    ..State::default()
                }),
                on_change: None,
                warn: Some(Arc::new(move |message| lock(&capture).push(message))),
            },
        )
        .expect("recover manager");
        assert_eq!(planner.state().phase, Phase::Idle);
        let warnings = lock(&warnings);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("nonsense"));
    }

    #[test]
    fn state_serialization_keeps_its_field_names_and_unknown_phase() {
        let serialized = serde_json::to_value(State {
            phase: Phase::Executing,
            plan_path: "PLAN.md".to_owned(),
            items: vec![ChecklistItem {
                step: 1,
                text: "work".to_owned(),
                completed: false,
            }],
            plan_hash: "hash".to_owned(),
        })
        .expect("serialize");
        assert_eq!(serialized["planPath"], "PLAN.md");
        assert_eq!(serialized["planHash"], "hash");
        let restored: State =
            serde_json::from_str(r#"{"phase":"future-phase","planPath":"PLAN.md"}"#)
                .expect("deserialize");
        assert_eq!(restored.phase, Phase::Unknown("future-phase".to_owned()));
    }

    #[test]
    fn state_callback_receives_each_transition_and_restores_state() {
        let root = Scratch::new();
        let published = Arc::new(Mutex::new(Vec::new()));
        let capture = published.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: None,
                on_change: Some(Arc::new(move |state| lock(&capture).push(state))),
                warn: None,
            },
        )
        .expect("manager");
        planner.enter();
        planner.exit();
        assert_eq!(lock(&published).len(), 2);
        assert_eq!(lock(&published)[0].phase, Phase::Planning);
        assert_eq!(lock(&published)[1].phase, Phase::Idle);

        let resumed = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Planning,
                    ..State::default()
                }),
                ..Options::default()
            },
        )
        .expect("resumed manager");
        assert_eq!(resumed.state().phase, Phase::Planning);
    }

    #[test]
    fn completing_last_step_keeps_plan_record_and_publishes_idle() {
        let root = Scratch::new();
        let plan = "- [ ] first\n- [ ] second\n";
        root.write("PLAN.md", plan);
        let published = Arc::new(Mutex::new(Vec::new()));
        let capture = published.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "PLAN.md".to_owned(),
                    plan_hash: hash_plan(plan.as_bytes()),
                    items: vec![
                        ChecklistItem {
                            step: 1,
                            text: "first".to_owned(),
                            completed: false,
                        },
                        ChecklistItem {
                            step: 2,
                            text: "second".to_owned(),
                            completed: false,
                        },
                    ],
                }),
                on_change: Some(Arc::new(move |state| lock(&capture).push(state))),
                warn: None,
            },
        )
        .expect("manager");
        assert_eq!(planner.track_text("[DONE:1] [DONE:2]"), 2);
        let state = planner.state();
        assert_eq!(state.phase, Phase::Idle);
        assert_eq!(state.plan_path, "PLAN.md");
        assert_eq!(state.items.len(), 2);
        assert_eq!(
            lock(&published).last().map(|state| &state.phase),
            Some(&Phase::Idle)
        );
    }

    #[test]
    fn edited_plan_drops_stale_completion_but_unedited_plan_keeps_it() {
        let root = Scratch::new();
        let original = "- [ ] set up database\n- [ ] delete staging data\n";
        let edited = "- [ ] delete staging data\n- [ ] set up database\n";
        root.write("PLAN.md", edited);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = warnings.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "PLAN.md".to_owned(),
                    plan_hash: hash_plan(original.as_bytes()),
                    items: vec![ChecklistItem {
                        step: 1,
                        text: "set up database".to_owned(),
                        completed: true,
                    }],
                }),
                on_change: None,
                warn: Some(Arc::new(move |message| lock(&capture).push(message))),
            },
        )
        .expect("manager");
        assert!(!planner.state().items[0].completed);
        assert_eq!(lock(&warnings).len(), 1);

        root.write("PLAN.md", original);
        let unchanged = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "PLAN.md".to_owned(),
                    plan_hash: hash_plan(original.as_bytes()),
                    items: vec![ChecklistItem {
                        step: 1,
                        text: "set up database".to_owned(),
                        completed: true,
                    }],
                }),
                ..Options::default()
            },
        )
        .expect("unchanged manager");
        assert!(unchanged.state().items[0].completed);
    }

    #[test]
    fn unreadable_restored_plan_recovers_to_idle_with_warning() {
        let root = Scratch::new();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = warnings.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "missing.md".to_owned(),
                    ..State::default()
                }),
                on_change: None,
                warn: Some(Arc::new(move |message| lock(&capture).push(message))),
            },
        )
        .expect("manager");
        assert_eq!(planner.state(), State::default());
        assert_eq!(lock(&warnings).len(), 1);
    }

    #[test]
    fn managers_in_one_workspace_do_not_share_state() {
        let root = Scratch::new();
        let first = manager(&root, None);
        let second = manager(&root, None);
        first.enter();
        assert_eq!(second.state().phase, Phase::Idle);
        second.toggle();
        second.toggle();
        assert_eq!(first.state().phase, Phase::Planning);
    }

    #[test]
    fn phase_toggles_keep_the_last_approved_plan_record() {
        let root = Scratch::new();
        let plan = "- [x] first\n- [ ] second\n";
        root.write("PLAN.md", plan);
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "PLAN.md".to_owned(),
                    items: vec![
                        ChecklistItem {
                            step: 1,
                            text: "first".to_owned(),
                            completed: true,
                        },
                        ChecklistItem {
                            step: 2,
                            text: "second".to_owned(),
                            completed: false,
                        },
                    ],
                    plan_hash: hash_plan(plan.as_bytes()),
                }),
                ..Options::default()
            },
        )
        .expect("manager");
        planner.enter();
        planner.toggle();
        planner.exit();
        let state = planner.state();
        assert_eq!(state.plan_path, "PLAN.md");
        assert_eq!(state.items.len(), 2);
        assert!(state.items[0].completed);
    }

    #[test]
    fn prompt_and_turn_update_switch_access_at_the_right_phase() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] work\n");
        let planner = manager(&root, None);
        planner.enter();
        assert!(
            planner
                .prompt("base")
                .contains("[PLANNER - PLANNING PHASE]")
        );
        approved_plan(&planner, "PLAN.md");
        let update = planner.prepare_next_turn("base", &assistant("still working"));
        assert_eq!(update.tool_access, ToolAccess::Executing);
        assert!(update.system_prompt.contains("[PLANNER - EXECUTING PLAN]"));
        assert!(update.system_prompt.contains("- [ ] 1. work"));
    }

    #[test]
    fn submit_tool_uses_existing_agent_types_and_sequential_execution() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] work\n");
        let planner = manager(&root, None);
        planner.enter();
        let tool = planner.tool();
        assert_eq!(tool.name, SUBMIT_TOOL_NAME);
        assert_eq!(
            tool.execution_mode,
            Some(agent::ToolExecutionMode::Sequential)
        );
        assert_eq!(tool.parameters["required"][0], "filePath");
        let result = (tool.execute)(
            agent::CancellationToken::default(),
            "tool-call".to_owned(),
            BTreeMap::from([("filePath".to_owned(), Value::String("PLAN.md".to_owned()))]),
            Arc::new(|_| {}),
        )
        .expect("tool execution");
        assert_eq!(result.details, Some(json!({"approved": true})));
        assert!(
            result.content[0]
                .plain_text()
                .is_some_and(|text| text.contains("Plan approved"))
        );
    }

    #[test]
    fn submit_passes_previous_denied_plan_to_versioned_reviewer() {
        let root = Scratch::new();
        let initial = "# Plan\n- [ ] First\n";
        root.write("plan.md", initial);
        let reviewer = Arc::new(VersionedReviewerStub {
            decisions: Mutex::new(vec![
                Decision {
                    approved: false,
                    feedback: "revise".to_owned(),
                },
                Decision {
                    approved: true,
                    feedback: String::new(),
                },
            ]),
            previous: Mutex::new(Vec::new()),
        });
        let planner = manager(&root, Some(reviewer.clone()));
        planner.enter();
        planner
            .submit(&agent::CancellationToken::default(), "plan.md")
            .expect("denied submit");
        root.write("plan.md", "# Plan\n- [ ] First\n- [ ] Second\n");
        planner
            .submit(&agent::CancellationToken::default(), "plan.md")
            .expect("approved submit");
        assert_eq!(
            lock(&reviewer.previous).as_slice(),
            &["".to_owned(), initial.to_owned()]
        );
    }

    #[test]
    fn submit_cancellation_is_recoverable_but_other_review_failure_is_not() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] Work\n");
        let planner = manager(
            &root,
            Some(Arc::new(ReviewerStub {
                decision: Decision::default(),
                error: Some(ReviewError::Cancelled),
            })),
        );
        planner.enter();
        let cancelled = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("recoverable cancellation");
        assert!(cancelled.text.contains("cancelled"));
        assert_eq!(planner.state().phase, Phase::Planning);

        planner.set_reviewer(Some(Arc::new(ReviewerStub {
            decision: Decision::default(),
            error: Some(ReviewError::Failed("network failed".to_owned())),
        })));
        assert!(matches!(
            planner.submit(&agent::CancellationToken::default(), "PLAN.md"),
            Err(PlannerError::Review(ReviewError::Failed(message))) if message == "network failed"
        ));
    }

    #[test]
    fn annotation_feedback_and_review_follow_up_match_the_review_workflow() {
        let feedback = build_annotation_feedback(
            &[Annotation {
                line: 4,
                quote: "a useful line".to_owned(),
                comment: "Add tests".to_owned(),
            }],
            "Keep commits small.",
            Some("# Revised\n- [ ] work"),
            "# Original\n- [ ] work",
        );
        assert!(feedback.contains("Line 4"));
        assert!(feedback.contains("## Overall notes"));
        assert!(feedback.contains("## Direct edits"));
        assert_eq!(
            build_annotation_feedback(&[], " ", Some("same"), "same"),
            ""
        );
        assert!(diff_review_request("diff --git a/a b/a").is_ok());
        assert!(matches!(
            diff_review_request(""),
            Err(CollectionError::NoText)
        ));
    }

    #[test]
    fn browser_reviewer_serves_escaped_page_and_accepts_a_decision() {
        let (opened_sender, opened_receiver) = mpsc::channel();
        let reviewer = BrowserReviewer {
            open_browser: Some(Arc::new(move |target: &str| {
                opened_sender
                    .send(target.to_owned())
                    .map_err(|error| io::Error::other(error.to_string()))
            })),
            poll_interval: Duration::from_millis(2),
            ..BrowserReviewer::default()
        };
        let cancellation = agent::CancellationToken::default();
        let waiting = cancellation.clone();
        let thread = thread::spawn(move || {
            reviewer.review(
                &waiting,
                "Review <script>",
                "# Plan\n- [ ] <script>alert(1)</script>",
            )
        });
        let target = opened_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("browser URL");
        let page = http_request(&target, "GET", "/", "");
        let body = response_body(&page);
        assert!(body.contains("Planner"));
        for feature in [
            "Contents",
            "Annotations",
            "Feedback",
            "Edit",
            "Copy plan",
            "Overall implementation notes",
        ] {
            assert!(body.contains(feature), "missing {feature:?} in {body}");
        }
        assert!(!body.contains("<script>alert(1)</script>"));
        // Every control on the page does something.
        assert!(!body.contains("Select line"));
        let token = review_token(&body);
        let response = http_request(
            &target,
            "POST",
            "/api/decision",
            &format!("action=deny&feedback=Needs+tests&token={token}"),
        );
        assert!(response.starts_with("HTTP/1.1 200"));
        let decision = thread.join().expect("review thread").expect("decision");
        assert_eq!(
            decision,
            Decision {
                approved: false,
                feedback: "Needs tests".to_owned()
            }
        );
    }

    #[test]
    fn browser_reviewer_supports_versions_and_json_decisions() {
        let (opened_sender, opened_receiver) = mpsc::channel();
        let reviewer = BrowserReviewer {
            open_browser: Some(Arc::new(move |target: &str| {
                opened_sender
                    .send(target.to_owned())
                    .map_err(|error| io::Error::other(error.to_string()))
            })),
            poll_interval: Duration::from_millis(2),
            ..BrowserReviewer::default()
        };
        let cancellation = agent::CancellationToken::default();
        let waiting = cancellation.clone();
        let thread = thread::spawn(move || {
            reviewer.review_version(
                &waiting,
                "Review",
                "# New\n- [ ] change",
                "# Old\n- [ ] old",
            )
        });
        let target = opened_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("browser URL");
        let page = response_body(&http_request(&target, "GET", "/", ""));
        assert!(page.contains("± Changes from previous submission"));
        assert!(page.contains("diff-row remove"));
        assert!(page.contains("diff-row add"));
        let token = review_token(&page);
        let body = format!(r#"{{"token":"{token}","approved":true,"feedback":"  note  "}}"#);
        let response = http_request(&target, "POST", "/api/decision.json", &body);
        assert!(response.starts_with("HTTP/1.1 204"));
        assert_eq!(
            thread.join().expect("review thread").expect("decision"),
            Decision {
                approved: true,
                feedback: "note".to_owned()
            }
        );
    }

    #[test]
    fn rendered_review_javascript_parses() {
        let node = Command::new("node").arg("--version").output();
        if node.is_err() {
            return;
        }
        let root = Scratch::new();
        let page = render_review_page(
            "Review",
            "# Plan `quoted`\n- [ ] don't break \\ paths\n<script>escaped</script>",
            "# Earlier",
            "token",
        );
        let script = page
            .split_once("<script>")
            .and_then(|(_, rest)| rest.split_once("</script>").map(|(script, _)| script))
            .expect("rendered script");
        let path = root.0.join("review.js");
        fs::write(&path, script).expect("write JavaScript");
        let output = Command::new("node")
            .arg("--check")
            .arg(&path)
            .output()
            .expect("run node");
        assert!(
            output.status.success(),
            "review JavaScript does not parse: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn browser_reviewer_rejects_non_loopback_hosts_and_honors_cancellation() {
        let cancellation = agent::CancellationToken::default();
        let invalid = BrowserReviewer {
            host: "0.0.0.0".to_owned(),
            ..BrowserReviewer::default()
        }
        .review(&cancellation, "x", "y");
        assert!(matches!(
            invalid,
            Err(ReviewError::Failed(message)) if message.contains("loopback")
        ));

        let cancelled = agent::CancellationToken::default();
        cancelled.cancel();
        assert_eq!(
            BrowserReviewer::default().review(&cancelled, "x", "y"),
            Err(ReviewError::Cancelled)
        );
    }

    #[test]
    fn local_annotation_collection_is_sorted_bounded_and_skips_noise() {
        let root = Scratch::new();
        root.write("docs/z.txt", "z");
        root.write("docs/a.md", "a");
        root.write("docs/code.rs", "not included");
        root.write("docs/node_modules/dependency.md", "not included");
        root.write("docs/.hidden/secret.md", "not included");
        let fetcher = fake_fetcher(UrlTextResponse {
            status: 200,
            final_url: Url::parse("https://example.test").expect("url"),
            content_type: None,
            body: Vec::new(),
        });
        let collector = TextCollector::with_fetcher(&root.0, fetcher)
            .expect("collector")
            .with_options(CollectionOptions {
                max_bytes: 200,
                max_files: 10,
                max_entries: 100,
                ..CollectionOptions::default()
            });
        let collected = collector.collect("docs").expect("collect folder");
        assert_eq!(collected.files, 2);
        assert!(collected.text.contains("## a.md"));
        assert!(collected.text.contains("## z.txt"));
        assert!(!collected.text.contains("not included"));
        assert!(
            collected.text.find("## a.md") < collected.text.find("## z.txt"),
            "directory output must be deterministic"
        );

        root.write("large.txt", "12345");
        let bounded = TextCollector::with_fetcher(
            &root.0,
            fake_fetcher(UrlTextResponse {
                status: 200,
                final_url: Url::parse("https://example.test").expect("url"),
                content_type: None,
                body: Vec::new(),
            }),
        )
        .expect("collector")
        .with_options(CollectionOptions {
            max_bytes: 4,
            ..CollectionOptions::default()
        });
        assert!(matches!(
            bounded.collect("large.txt"),
            Err(CollectionError::TooLarge { limit: 4 })
        ));
    }

    #[test]
    fn local_annotation_collection_confines_paths_and_limits_folder_files() {
        let root = Scratch::new();
        let outside = Scratch::new();
        outside.write("outside.txt", "secret");
        root.write("docs/a.md", "a");
        root.write("docs/b.md", "b");
        let collector = TextCollector::with_fetcher(
            &root.0,
            fake_fetcher(UrlTextResponse {
                status: 200,
                final_url: Url::parse("https://example.test").expect("url"),
                content_type: None,
                body: Vec::new(),
            }),
        )
        .expect("collector")
        .with_options(CollectionOptions {
            max_bytes: 100,
            max_files: 1,
            max_entries: 100,
            ..CollectionOptions::default()
        });
        assert!(matches!(
            collector.collect("../outside.txt"),
            Err(CollectionError::UnsafePath(_))
        ));
        assert!(matches!(
            collector.collect("docs"),
            Err(CollectionError::TooManyFiles { limit: 1 })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn local_annotation_collection_refuses_symlinked_targets() {
        use std::os::unix::fs::symlink;

        let root = Scratch::new();
        let outside = Scratch::new();
        outside.write("secret.md", "secret");
        symlink(outside.0.join("secret.md"), root.0.join("linked.md")).expect("symlink");
        let collector = TextCollector::with_fetcher(
            &root.0,
            fake_fetcher(UrlTextResponse {
                status: 200,
                final_url: Url::parse("https://example.test").expect("url"),
                content_type: None,
                body: Vec::new(),
            }),
        )
        .expect("collector");
        assert!(matches!(
            collector.collect("linked.md"),
            Err(CollectionError::UnsafePath(_))
        ));
    }

    #[test]
    fn url_annotation_collection_checks_scheme_host_status_and_byte_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let root = Scratch::new();
        let collector = TextCollector::with_fetcher(
            &root.0,
            Arc::new(FakeFetcher {
                response: Ok(UrlTextResponse {
                    status: 200,
                    final_url: Url::parse("https://example.test/final").expect("url"),
                    content_type: Some("text/plain".to_owned()),
                    body: b"annotate me".to_vec(),
                }),
                calls: calls.clone(),
            }),
        )
        .expect("collector");
        let collected = collector
            .collect("https://example.test/start")
            .expect("url collection");
        assert_eq!(collected.text, "annotate me");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(matches!(
            collector.collect("file:///tmp/secret"),
            Err(CollectionError::InvalidUrl(_))
        ));
        assert!(matches!(
            collector.collect("http://127.0.0.1/private"),
            Err(CollectionError::InvalidUrl(_))
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let root = Scratch::new();
        let status = TextCollector::with_fetcher(
            &root.0,
            fake_fetcher(UrlTextResponse {
                status: 404,
                final_url: Url::parse("https://example.test/missing").expect("url"),
                content_type: None,
                body: Vec::new(),
            }),
        )
        .expect("collector");
        assert!(matches!(
            status.collect("https://example.test/missing"),
            Err(CollectionError::HttpStatus { status: 404, .. })
        ));
    }

    #[test]
    fn last_assistant_collection_uses_existing_llm_message_types() {
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("user", 1)),
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![
                    llm::ContentBlock::text("answer"),
                    llm::ContentBlock::ToolCall(tool_call("read", Some("a.md"))),
                ],
                ..llm::AssistantMessage::default()
            })),
        ];
        let collected = collect_last_assistant_response(&messages).expect("last assistant");
        assert_eq!(collected.text, "answer [read]");
        assert_eq!(collected.origin, TextOrigin::AssistantMessage);
        assert!(matches!(
            collect_last_assistant_response(&[]),
            Err(CollectionError::NoAssistantResponse)
        ));
    }

    fn review_session(address: SocketAddr) -> ReviewSession<'static> {
        ReviewSession {
            address,
            token: "secret",
            title: "Review",
            markdown: "# Plan\n- [ ] step",
            previous: "",
        }
    }

    /// Serves a request from memory and refuses every response write, like
    /// a tab closed the instant its decision was posted.
    struct BrokenResponseStream(io::Cursor<Vec<u8>>);

    impl Read for BrokenResponseStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for BrokenResponseStream {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Sends part of a request and then stalls. The second read cancels the
    /// review the way a user aborting the turn would, and reports the kind of
    /// error a socket read timeout produces.
    struct StalledStream {
        reads: usize,
        cancellation: agent::CancellationToken,
    }

    impl Read for StalledStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if self.reads == 1 {
                let partial = b"GET / HTTP/1.1\r\nHost: 127.0.0.1:1\r\n";
                buffer[..partial.len()].copy_from_slice(partial);
                return Ok(partial.len());
            }
            self.cancellation.cancel();
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        }
    }

    impl Write for StalledStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Delivers one header byte per read without ever finishing the request.
    struct DrippingStream;

    impl Read for DrippingStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            thread::sleep(Duration::from_millis(1));
            buffer[0] = b'x';
            Ok(1)
        }
    }

    impl Write for DrippingStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn accepted_review_sockets_are_switched_back_to_blocking_mode() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        let address = listener.local_addr().expect("address");
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect");
            release_receiver.recv().expect("server ready");
            write!(
                stream,
                "GET / HTTP/1.1\r\nHost: {address}\r\nContent-Length: 0\r\n\r\n"
            )
            .expect("write request");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        });
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        // Stand in for a BSD kernel handing the listener's O_NONBLOCK down.
        stream
            .set_nonblocking(true)
            .expect("inherit non-blocking mode");
        configure_review_stream(&stream).expect("configure");
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("short timeout");
        let mut stream = stream;
        let started = Instant::now();
        assert!(stream.read(&mut [0_u8; 1]).is_err());
        assert!(
            started.elapsed() >= Duration::from_millis(40),
            "a blocking read must wait for its timeout instead of failing at once"
        );
        release_sender.send(()).expect("release client");
        let served = serve_review_connection(
            &mut stream,
            &review_session(address),
            &agent::CancellationToken::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .expect("serve");
        assert!(served.is_none());
        drop(stream);
        let response = client.join().expect("client");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[test]
    fn a_submitted_decision_survives_a_failed_response_write() {
        let address: SocketAddr = "127.0.0.1:4321".parse().expect("address");
        let body = "action=approve&feedback=ship+it&token=secret";
        let request = format!(
            "POST /api/decision HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = BrokenResponseStream(io::Cursor::new(request.into_bytes()));
        let decision = serve_review_connection(
            &mut stream,
            &review_session(address),
            &agent::CancellationToken::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .expect("serve")
        .expect("decision");
        assert_eq!(
            decision,
            Decision {
                approved: true,
                feedback: "ship it".to_owned()
            }
        );
    }

    #[test]
    fn accept_failures_from_a_vanished_peer_are_transient() {
        assert!(accept_error_is_transient(io::ErrorKind::ConnectionAborted));
        assert!(accept_error_is_transient(io::ErrorKind::ConnectionReset));
        assert!(accept_error_is_transient(io::ErrorKind::Interrupted));
        assert!(!accept_error_is_transient(io::ErrorKind::Other));
    }

    #[test]
    fn a_stalled_review_connection_notices_cancellation_between_reads() {
        let cancellation = agent::CancellationToken::default();
        let mut stream = StalledStream {
            reads: 0,
            cancellation: cancellation.clone(),
        };
        let address: SocketAddr = "127.0.0.1:1".parse().expect("address");
        let result = serve_review_connection(
            &mut stream,
            &review_session(address),
            &cancellation,
            Instant::now() + Duration::from_secs(30),
        );
        assert_eq!(result, Err(ReviewError::Cancelled));
        assert_eq!(
            stream.reads, 2,
            "a cancelled review must stop reading at once"
        );
    }

    #[test]
    fn a_review_connection_is_closed_at_its_deadline() {
        let cancellation = agent::CancellationToken::default();
        let deadline = Instant::now() + Duration::from_millis(30);
        let Err(error) = read_http_request(&mut DrippingStream, &cancellation, deadline) else {
            panic!("the deadline must end the request");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(Instant::now() >= deadline);

        let address: SocketAddr = "127.0.0.1:1".parse().expect("address");
        let served = serve_review_connection(
            &mut DrippingStream,
            &review_session(address),
            &cancellation,
            Instant::now() + Duration::from_millis(30),
        )
        .expect("a timed-out request is answered and the review continues");
        assert!(served.is_none());
    }

    #[test]
    fn review_tokens_are_distinct_hex_digests() {
        let first = generate_review_token();
        let second = generate_review_token();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn detached_helpers_get_null_stdio_and_are_reaped() {
        let root = Scratch::new();
        let marker = root.0.join("stdin.txt");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(r#"if read -r line; then echo "got:$line" > "$1"; else echo eof > "$1"; fi"#)
            .arg("sh")
            .arg(&marker);
        let id = spawn_detached(&mut command).expect("spawn helper");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut contents = String::new();
        while Instant::now() < deadline {
            contents = fs::read_to_string(&marker).unwrap_or_default();
            if !contents.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            contents.trim(),
            "eof",
            "the helper must not inherit the session's stdin"
        );
        assert_helper_reaped(id);
    }

    /// A reaped child loses its `/proc` entry; a zombie keeps it in state Z.
    #[cfg(target_os = "linux")]
    fn assert_helper_reaped(id: u32) {
        let entry = PathBuf::from(format!("/proc/{id}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while entry.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!entry.exists(), "the helper was left as a zombie");
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn assert_helper_reaped(_: u32) {}

    #[cfg(unix)]
    #[test]
    fn rooted_inputs_through_a_symlinked_root_spelling_are_confined_correctly() {
        use std::os::unix::fs::symlink;

        let real = Scratch::new();
        real.write("plans/plan.md", "# Plan\n- [ ] step");
        real.write("docs/a.md", "notes");
        let aliases = Scratch::new();
        aliases.write("outside.md", "outside");
        // The same workspace spelled through a symlink, the way macOS spells
        // `/private/tmp` as `/tmp`.
        let alias = aliases.0.join("workspace");
        symlink(&real.0, &alias).expect("alias root");
        let spelled = |relative: &str| {
            alias
                .join(relative)
                .to_str()
                .expect("utf-8 path")
                .to_owned()
        };
        let outside = aliases.0.join("outside.md");
        let outside = outside.to_str().expect("utf-8 path");

        let manager = Manager::new(&alias, None, Options::default()).expect("manager");
        assert_ne!(manager.root(), alias, "the root is stored canonical");
        assert!(manager.is_plan_path_allowed(&spelled("plans/plan.md")));
        assert!(manager.is_plan_path_allowed(&spelled("plans/unwritten.md")));
        assert_eq!(
            manager
                .read_plan(&spelled("plans/plan.md"))
                .expect("read plan"),
            b"# Plan\n- [ ] step"
        );
        assert!(!manager.is_plan_path_allowed(outside));

        let collector = TextCollector::with_fetcher(
            &alias,
            fake_fetcher(UrlTextResponse {
                status: 200,
                final_url: Url::parse("https://example.test").expect("url"),
                content_type: None,
                body: Vec::new(),
            }),
        )
        .expect("collector");
        let collected = collector
            .collect(&spelled("docs/a.md"))
            .expect("collect through the alias");
        assert_eq!(collected.text, "notes");
        assert!(matches!(
            collector.collect(outside),
            Err(CollectionError::UnsafePath(_))
        ));
    }

    /// Approves, but only after leaving planner mode the way `/planner` does
    /// while a browser tab is still open.
    struct PhaseFlippingReviewer(Manager);

    impl Reviewer for PhaseFlippingReviewer {
        fn review(
            &self,
            _: &agent::CancellationToken,
            _: &ReviewRequest,
        ) -> Result<Decision, ReviewError> {
            self.0.exit();
            Ok(Decision {
                approved: true,
                feedback: String::new(),
            })
        }
    }

    #[test]
    fn an_approval_after_planning_ended_does_not_start_execution() {
        let root = Scratch::new();
        root.write("plan.md", "# Plan\n- [ ] step");
        let manager = manager(&root, None);
        manager.set_reviewer(Some(Arc::new(PhaseFlippingReviewer(manager.clone()))));
        manager.enter();
        let result = manager
            .submit(&agent::CancellationToken::default(), "plan.md")
            .expect("submit");
        assert!(!result.approved);
        assert!(
            result.text.contains("Not in Planner mode"),
            "{}",
            result.text
        );
        assert_eq!(manager.state().phase, Phase::Idle);
        // Break the reviewer/manager reference cycle before the scratch drops.
        manager.set_reviewer(None);
    }

    #[test]
    fn review_feedback_is_framed_by_kind_and_empty_feedback_starts_no_turn() {
        let decision = |approved: bool, feedback: &str| Decision {
            approved,
            feedback: feedback.to_owned(),
        };
        for kind in [ReviewKind::Code, ReviewKind::Annotation] {
            assert_eq!(
                review_feedback_prompt(kind, "the change", &decision(true, "  ")),
                None
            );
            // A denial without notes gives the agent nothing to act on.
            assert_eq!(
                review_feedback_prompt(kind, "the change", &decision(false, "")),
                None
            );
        }
        let findings = review_feedback_prompt(
            ReviewKind::Code,
            "the code changes",
            &decision(false, "bug"),
        )
        .expect("code findings");
        assert!(findings.contains("bug"));
        assert!(findings.ends_with(REVIEW_DENIED_SUFFIX));
        assert!(findings.contains("Do not change any code until"));
        let notes =
            review_feedback_prompt(ReviewKind::Code, "the code changes", &decision(true, "nit"))
                .expect("approval notes");
        assert!(notes.contains("non-blocking guidance"));
        assert!(!notes.contains(REVIEW_DENIED_SUFFIX.trim()));
        let annotation =
            review_feedback_prompt(ReviewKind::Annotation, "notes.md", &decision(false, "fix"))
                .expect("annotation");
        assert!(annotation.contains("Please address the annotation feedback above."));
        assert!(!annotation.contains(REVIEW_DENIED_SUFFIX.trim()));
    }

    #[test]
    fn planning_allows_only_listed_tools_and_other_phases_gate_nothing() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] work\n");
        let planner = manager(&root, None);
        let blocked = [
            "ralph_start",
            "ralph_done",
            "computer_use_linux_click",
            "aperture_connector_tool_call",
            "mcp",
            MARK_DONE_TOOL_NAME,
        ];
        for name in blocked {
            assert_eq!(planner.before_tool_call(&tool_call(name, None)), None);
        }
        planner.enter();
        for name in blocked {
            let gate = planner
                .before_tool_call(&tool_call(name, None))
                .unwrap_or_else(|| panic!("{name} ran during planning"));
            assert!(gate.block);
            assert!(gate.reason.contains(name), "{}", gate.reason);
        }
        for name in [
            "read",
            "ls",
            "grep",
            "find",
            "web_search",
            "aperture_connector_tool_describe",
            SUBMIT_TOOL_NAME,
        ] {
            assert_eq!(
                planner.before_tool_call(&tool_call(name, None)),
                None,
                "{name}"
            );
        }
        approved_plan(&planner, "PLAN.md");
        for name in blocked.iter().chain(&["bash"]) {
            assert_eq!(planner.before_tool_call(&tool_call(name, None)), None);
        }
    }

    #[test]
    fn marking_a_step_done_reports_progress_without_rewriting_the_prompt() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] first\n- [ ] second\n");
        let published = Arc::new(Mutex::new(Vec::new()));
        let capture = published.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                on_change: Some(Arc::new(move |state| lock(&capture).push(state))),
                ..Options::default()
            },
        )
        .expect("manager");
        approved_plan(&planner, "PLAN.md");
        let executing = planner.prompt("base");
        assert!(executing.contains("[PLANNER - EXECUTING PLAN]"));
        assert!(executing.contains("- [ ] 1. first"));
        assert!(executing.contains(MARK_DONE_TOOL_NAME));

        let first = planner.mark_done(1);
        assert_eq!(first.step, Some(1));
        assert!(first.text.contains("1/2 steps complete"), "{}", first.text);
        assert!(first.text.contains("- [ ] 2. second"));
        assert!(lock(&published).last().expect("published").items[0].completed);
        // The provider's cached prompt prefix survives a completed step.
        assert_eq!(planner.prompt("base"), executing);
        assert_eq!(
            planner
                .prepare_next_turn("base", &assistant("ok"))
                .system_prompt,
            executing
        );

        let last = planner.mark_done(2);
        assert!(last.text.contains("plan mode has ended"), "{}", last.text);
        assert_eq!(planner.state().phase, Phase::Idle);
        assert!(planner.prompt("base").contains("[PLANNER - PLAN MODE OFF]"));
        assert_eq!(
            planner.mark_done(1).text,
            "Error: No approved plan is executing."
        );
    }

    #[test]
    fn mark_done_tool_accepts_whole_numbers_and_rejects_other_steps() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] first\n- [ ] second\n- [ ] third\n");
        let planner = manager(&root, None);
        let tool = planner.mark_done_tool();
        assert_eq!(tool.name, MARK_DONE_TOOL_NAME);
        assert_eq!(tool.parameters["required"][0], "step");
        let call = |step: Value| {
            (tool.execute)(
                agent::CancellationToken::default(),
                "call".to_owned(),
                BTreeMap::from([("step".to_owned(), step)]),
                Arc::new(|_| {}),
            )
            .expect("soft tool result")
        };
        let text =
            |result: &agent::ToolResult| result.content[0].plain_text().expect("text").to_owned();
        let idle = call(json!(1));
        assert_eq!(text(&idle), "Error: No approved plan is executing.");
        assert_eq!(idle.details, Some(json!({"completed": false})));

        approved_plan(&planner, "PLAN.md");
        let whole = call(json!(1));
        assert_eq!(whole.details, Some(json!({"completed": true, "step": 1})));
        let float = call(json!(2.0));
        assert_eq!(float.details, Some(json!({"completed": true, "step": 2})));
        for bad in [json!(9), json!(0), json!(1.5), json!("3")] {
            let result = call(bad.clone());
            assert_eq!(result.details, Some(json!({"completed": false})), "{bad}");
            assert!(text(&result).contains("does not exist"), "{bad}");
        }
        let state = planner.state();
        assert_eq!(state.phase, Phase::Executing);
        assert_eq!(
            state
                .items
                .iter()
                .map(|item| item.completed)
                .collect::<Vec<_>>(),
            [true, true, false]
        );
    }

    #[test]
    fn plan_mode_off_notice_follows_only_an_ended_plan_mode() {
        let root = Scratch::new();
        let planner = manager(&root, None);
        // A session that never planned carries nothing.
        assert_eq!(planner.prompt("base"), "base");
        planner.toggle();
        assert!(planner.prompt("base").contains(PLANNING_PROMPT.trim()));
        planner.toggle();
        let idle = planner.prompt("base");
        assert!(idle.contains("[PLANNER - PLAN MODE OFF]"));
        assert!(!idle.contains("[PLANNER - PLANNING PHASE]"));
        // The notice stays for the idle session, and planning again replaces it.
        assert_eq!(planner.prompt("base"), idle);
        planner.enter();
        let planning = planner.prompt("base");
        assert!(!planning.contains("PLAN MODE OFF"));
        assert!(planning.contains("supersedes every earlier Planner instruction"));
    }

    #[test]
    fn planning_prompt_teaches_the_turn_ending_rule_and_a_parsable_checklist() {
        for phrase in [
            "### Ending Your Turn",
            "Calling planner_submit_plan when the plan is ready for review.",
            "`plans/<short-name>.md`",
            "Web search is fine.",
        ] {
            assert!(PLANNING_PROMPT.contains(phrase), "missing {phrase:?}");
        }
        // The example checklist must be one the parser reads.
        assert_eq!(parse_checklist(PLANNING_PROMPT).len(), 2);
    }

    /// Signals when the review opens, then waits for its cancellation the
    /// way an unattended browser tab does.
    struct WaitingReviewer(Mutex<mpsc::Sender<()>>);

    impl Reviewer for WaitingReviewer {
        fn review(
            &self,
            cancellation: &agent::CancellationToken,
            _: &ReviewRequest,
        ) -> Result<Decision, ReviewError> {
            let _ = lock(&self.0).send(());
            let give_up = Instant::now() + Duration::from_secs(10);
            while !cancellation.is_cancelled() {
                if Instant::now() > give_up {
                    return Err(ReviewError::Failed("never cancelled".to_owned()));
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(ReviewError::Cancelled)
        }
    }

    #[test]
    fn leaving_planning_or_aborting_the_turn_closes_the_open_review() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] work\n");
        let (opened, open) = mpsc::channel();
        let planner = manager(&root, Some(Arc::new(WaitingReviewer(Mutex::new(opened)))));

        planner.enter();
        let submitting = planner.clone();
        let review = thread::spawn(move || {
            submitting.submit(&agent::CancellationToken::default(), "PLAN.md")
        });
        open.recv_timeout(Duration::from_secs(5))
            .expect("review open");
        planner.toggle();
        let result = review.join().expect("submit thread").expect("submit");
        assert!(!result.approved);
        assert!(result.text.contains("Planning ended"), "{}", result.text);
        assert_eq!(planner.state().phase, Phase::Idle);

        // Aborting the turn closes it too, and planning continues.
        planner.enter();
        let turn = agent::CancellationToken::default();
        let aborted = turn.clone();
        let submitting = planner.clone();
        let review = thread::spawn(move || submitting.submit(&aborted, "PLAN.md"));
        open.recv_timeout(Duration::from_secs(5))
            .expect("review open");
        turn.cancel();
        let result = review.join().expect("submit thread").expect("submit");
        assert!(
            result.text.contains("Plan review was cancelled"),
            "{}",
            result.text
        );
        assert_eq!(planner.state().phase, Phase::Planning);
    }

    /// Rewrites the plan file while the review is open, then approves.
    struct EditingReviewer(PathBuf, &'static str);

    impl Reviewer for EditingReviewer {
        fn review(
            &self,
            _: &agent::CancellationToken,
            _: &ReviewRequest,
        ) -> Result<Decision, ReviewError> {
            fs::write(&self.0, self.1).expect("edit plan during review");
            Ok(Decision {
                approved: true,
                feedback: String::new(),
            })
        }
    }

    #[test]
    fn an_approval_does_not_cover_edits_made_during_the_review() {
        let root = Scratch::new();
        root.write("PLAN.md", "# Plan\n- [ ] safe step\n");
        let path = root.0.join("PLAN.md");
        let planner = manager(
            &root,
            Some(Arc::new(EditingReviewer(
                path.clone(),
                "# Plan\n- [ ] safe step\n- [ ] drop the database\n",
            ))),
        );
        planner.enter();
        let result = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("submit");
        assert!(!result.approved);
        assert!(
            result.text.contains("changed while it was under review"),
            "{}",
            result.text
        );
        assert_eq!(planner.state().phase, Phase::Planning);

        // Line endings alone are not an edit.
        fs::write(&path, "# Plan\n- [ ] safe step\n").expect("restore plan");
        planner.set_reviewer(Some(Arc::new(EditingReviewer(
            path,
            "# Plan\r\n- [ ] safe step\r\n",
        ))));
        let result = planner
            .submit(&agent::CancellationToken::default(), "PLAN.md")
            .expect("submit");
        assert!(result.approved, "{}", result.text);
    }

    #[test]
    fn the_change_view_compares_one_plan_file_with_itself_within_a_planning_cycle() {
        let root = Scratch::new();
        root.write("a.md", "# A\n- [ ] one\n");
        root.write("b.md", "# B\n- [ ] two\n");
        let deny = Decision {
            approved: false,
            feedback: "again".to_owned(),
        };
        let approve = Decision {
            approved: true,
            feedback: String::new(),
        };
        let reviewer = Arc::new(VersionedReviewerStub {
            decisions: Mutex::new(vec![
                deny.clone(),
                deny.clone(),
                deny,
                approve.clone(),
                approve,
            ]),
            previous: Mutex::new(Vec::new()),
        });
        let planner = manager(&root, Some(reviewer.clone()));
        planner.enter();
        let submit = |path: &str| {
            planner
                .submit(&agent::CancellationToken::default(), path)
                .expect("submit")
        };
        submit("a.md");
        submit("b.md");
        submit("./a.md");
        assert!(submit("a.md").approved);
        planner.exit();
        planner.enter();
        submit("a.md");
        assert_eq!(
            lock(&reviewer.previous).as_slice(),
            &[
                String::new(),
                String::new(),
                "# A\n- [ ] one\n".to_owned(),
                "# A\n- [ ] one\n".to_owned(),
                String::new(),
            ]
        );
    }

    #[test]
    fn submit_trims_its_path_names_a_missing_plan_and_explains_a_denial() {
        let root = Scratch::new();
        root.write("PLAN.md", "- [ ] work\n");
        let planner = manager(
            &root,
            Some(Arc::new(ReviewerStub {
                decision: Decision {
                    approved: false,
                    feedback: "add tests".to_owned(),
                },
                error: None,
            })),
        );
        planner.enter();
        let missing = planner
            .submit(&agent::CancellationToken::default(), "missing.md")
            .expect("missing");
        assert!(
            missing.text.contains("missing.md does not exist"),
            "{}",
            missing.text
        );
        let empty = planner
            .submit(&agent::CancellationToken::default(), "  ")
            .expect("empty path");
        assert!(empty.text.contains("requires a filePath"), "{}", empty.text);
        let denied = planner
            .submit(&agent::CancellationToken::default(), " PLAN.md \n")
            .expect("denied");
        assert!(denied.text.starts_with("YOUR PLAN WAS NOT APPROVED."));
        assert!(denied.text.contains("Your plan is saved at: PLAN.md\n"));
        assert!(
            denied
                .text
                .contains("Do not resubmit the same plan unchanged.")
        );
        assert!(denied.text.ends_with("add tests"));
    }

    #[test]
    fn checklist_progress_survives_edits_that_keep_the_steps() {
        let root = Scratch::new();
        let approved = "# Plan\n- [ ] set up database\n- [ ] migrate\n";
        root.write(
            "PLAN.md",
            "# Plan\r\nSome added context.\r\n- [ ] set up database\r\n- [x] migrate\r\n",
        );
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let capture = warnings.clone();
        let planner = Manager::new(
            &root.0,
            None,
            Options {
                initial: Some(State {
                    phase: Phase::Executing,
                    plan_path: "PLAN.md".to_owned(),
                    plan_hash: hash_plan(approved.as_bytes()),
                    items: vec![
                        ChecklistItem {
                            step: 1,
                            text: "set up database".to_owned(),
                            completed: true,
                        },
                        ChecklistItem {
                            step: 2,
                            text: "migrate".to_owned(),
                            completed: false,
                        },
                    ],
                }),
                on_change: None,
                warn: Some(Arc::new(move |message| lock(&capture).push(message))),
            },
        )
        .expect("manager");
        let state = planner.state();
        assert!(state.items.iter().all(|item| item.completed), "{state:?}");
        assert!(lock(&warnings).is_empty(), "{:?}", lock(&warnings));
    }

    #[test]
    fn change_view_aligns_lines_instead_of_comparing_positions() {
        let rows = |html: &str, class: &str| html.matches(&format!("diff-row {class}")).count();
        let inserted = render_line_diff("a\nb\nc", "x\na\nb\nc");
        assert_eq!(rows(&inserted, "add"), 1, "{inserted}");
        assert_eq!(rows(&inserted, "remove"), 0, "{inserted}");
        assert!(inserted.contains("<span>+1</span>x"));

        let replaced = render_line_diff("a\nb\nc", "a\nB\nc\nd");
        assert!(replaced.contains("<span>-2</span>b"), "{replaced}");
        assert!(replaced.contains("<span>+2</span>B"), "{replaced}");
        assert!(replaced.contains("<span>+4</span>d"), "{replaced}");
        assert_eq!(rows(&replaced, "remove"), 1);
        assert_eq!(rows(&replaced, "add"), 2);

        let same = render_line_diff("a\r\nb", "a\nb");
        assert!(same.contains("No line changes."));
        assert_eq!(rows(&same, "add") + rows(&same, "remove"), 0);
    }

    /// Serves a request from memory and keeps the response.
    struct MemoryStream {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for MemoryStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for MemoryStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn decisions_marked_cross_origin_by_the_browser_are_refused() {
        let address: SocketAddr = "127.0.0.1:4321".parse().expect("address");
        let post = |extra: &str| {
            let body = "action=approve&token=secret";
            let request = format!(
                "POST /api/decision HTTP/1.1\r\nHost: {address}\r\n{extra}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = MemoryStream {
                input: io::Cursor::new(request.into_bytes()),
                output: Vec::new(),
            };
            let decision = serve_review_connection(
                &mut stream,
                &review_session(address),
                &agent::CancellationToken::default(),
                Instant::now() + Duration::from_secs(5),
            )
            .expect("serve");
            (
                decision,
                String::from_utf8(stream.output).expect("response"),
            )
        };
        for refused in [
            "Origin: http://evil.test\r\n",
            "Origin: null\r\n",
            "Origin: http://127.0.0.1:9999\r\n",
            "Origin: http://127.0.0.1:4321\r\nSec-Fetch-Site: cross-site\r\n",
            "Sec-Fetch-Site: same-site\r\n",
        ] {
            let (decision, response) = post(refused);
            assert_eq!(decision, None, "{refused:?}");
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{refused:?}: {response}"
            );
        }
        for accepted in [
            "",
            "Origin: http://127.0.0.1:4321\r\n",
            "Origin: http://evil.test\r\nSec-Fetch-Site: same-origin\r\n",
            // What a browser sends for the page's own form under a
            // no-referrer policy: the Approve that 0.7.0 refused.
            "Origin: null\r\nSec-Fetch-Site: same-origin\r\n",
        ] {
            let (decision, response) = post(accepted);
            assert!(
                decision.is_some_and(|decision| decision.approved),
                "{accepted:?}: {response}"
            );
        }
    }

    fn fake_fetcher(response: UrlTextResponse) -> Arc<dyn UrlTextFetcher> {
        Arc::new(FakeFetcher {
            response: Ok(response),
            calls: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn http_request(target: &str, method: &str, path: &str, body: &str) -> String {
        let url = Url::parse(target).expect("review URL");
        let host = url.host_str().expect("review host");
        let port = url.port_or_known_default().expect("review port");
        let mut stream = TcpStream::connect((host, port)).expect("connect review server");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let host_header = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read response");
        response
    }

    fn response_body(response: &str) -> String {
        response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .expect("HTTP body")
    }

    fn review_token(page: &str) -> String {
        page.split_once(r#"name="token" value=""#)
            .and_then(|(_, rest)| rest.split_once('"').map(|(token, _)| token.to_owned()))
            .expect("review token")
    }
}
