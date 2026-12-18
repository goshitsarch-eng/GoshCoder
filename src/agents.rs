//! Coding agents GoshCoder drives.
//!
//! Some subscriptions may only be used through their vendor's own coding
//! agent. GoshCoder can still put its interface on that work without touching
//! the credential: it starts the agent the user installed and signed in to,
//! in the mode the vendor documents for being driven by another program,
//! hands it the user's messages and shows what it does. The agent runs the
//! model, its own tools, its own sandbox and its own approvals; GoshCoder is
//! the front end.
//!
//! This module is the half that does not depend on which agent it is:
//!
//! - **A turn as events.** A [`Driver`] opens a [`Session`]; sending it a
//!   message yields [`Event`]s (text, reasoning, a tool call starting and
//!   ending, a request for approval, a question, the end of the turn).
//! - **A model like any other.** [`Bridge::run`] is what the provider layer
//!   calls for a model whose `api` is [`API`]. One agent turn spans several
//!   of GoshCoder's: each call returns the reply so far up to the next tool
//!   call the agent makes, and that call is recorded as a tool call of a
//!   family the agent loop routes back here
//!   ([`crate::agent::Agent::set_external_tools`]). Its "execution" is
//!   waiting for the agent's own. The transcript, the session log, exports
//!   and every listener therefore see ordinary assistant messages and tool
//!   results.
//! - **Nothing waits on nobody.** A request for approval or a question is put
//!   to the user through the [`Asker`] the interface registered. Without one
//!   (a non-interactive run), and always for a consultation, an approval is
//!   declined and a question dismissed, and the agent is told so. Cancelling
//!   interrupts the agent; an agent that does not stop is closed.
//! - **One agent session per conversation and purpose.** Coding and
//!   consulting never share one: a request without tools is a consultation
//!   and gets its own, opened so that it cannot change anything.
//! - **The user's MCP servers go with the work.** An agent whose vendor
//!   documents a way to hand a session servers ([`Driver::takes_mcp_servers`])
//!   is handed the ones the user set up ([`crate::mcp_config`]), for work
//!   that may act and for nothing else: a consultation gets none, and a
//!   session gives its servers up while a plan is made. An agent with no
//!   such way uses the servers set up in the agent itself, and the user is
//!   told so once.
//!
//! What GoshCoder does not do: read, store or forward the agent's
//! credential, change how it authenticates, or use it as a bare model
//! endpoint for GoshCoder's own tools.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{agent, llm};

/// `llm::Model::api` of every model served by a driven agent.
pub const API: &str = "agent-session";

/// How often a waiting party looks again.
const TICK: Duration = Duration::from_millis(40);
/// How long an interrupted agent is given to end its turn before its session
/// is closed under it.
const INTERRUPT_GRACE: Duration = Duration::from_secs(8);
/// Earlier conversation handed to an agent session that starts in the middle
/// of one, in characters.
const PREAMBLE_BUDGET: usize = 24_000;
/// Agent sessions remembered for resuming.
const REMEMBERED_SESSIONS: usize = 300;
/// How long the end of a command an agent left running in the background is
/// waited for when the agent's turn ends first. Configurable via Auto Mode
/// (`backgroundMaxWaitSeconds`); defaults to 4 hours so multi-hour QEMU,
/// kernel, compiler, and sanitizer test suites are not abandoned at 30 minutes.
pub const BACKGROUND_WAIT: Duration =
    Duration::from_secs(crate::background::DEFAULT_BACKGROUND_JOB_TIMEOUT_SECS);

pub fn is_agent_api(api: &str) -> bool {
    api == API
}

/// Whether `provider` is one of the official external coding agents GoshCoder drives.
pub fn is_agent_provider(provider: &str) -> bool {
    !program(provider).is_empty()
}

// ---------------------------------------------------------------------------
// What a driver reports

/// What an agent session is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// The work itself: the agent may edit and run things, subject to its
    /// own approvals, which the user answers.
    Coding,
    /// A second opinion: nothing may be changed and nobody is asked.
    Consult,
}

impl Role {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Consult => "consult",
        }
    }
}

/// How much an agent may do without asking.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Permissions {
    /// Nothing may be changed and no permission is given: a consultation,
    /// or the planning phase of the work.
    ReadOnly,
    /// The agent's own rules, and what it asks is put to the user.
    #[default]
    Ask,
    /// The agent's own mode for allowing everything, which the user chose:
    /// all of its tools, nothing asked first, and no sandbox where the mode
    /// lifts one. Not answers of yes given here on the user's behalf.
    Full,
}

impl Permissions {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Ask => "ask",
            Self::Full => "full",
        }
    }

    /// The levels a user can choose: `ask` and `full`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "ask" | "default" | "off" => Some(Self::Ask),
            "full" | "yolo" | "on" => Some(Self::Full),
            _ => None,
        }
    }

    fn stored(text: &str) -> Self {
        match text {
            "read-only" => Self::ReadOnly,
            "full" => Self::Full,
            _ => Self::Ask,
        }
    }
}

/// Truthful classification of how read-only execution is enforced during an
/// Independent Audit for a given provider. Textual instructions alone are NEVER
/// described as an enforced sandbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditReadOnlyEnforcement {
    /// Provider exposes an official enforced read-only sandbox/tool allow-list.
    Enforced(&'static str),
    /// Provider exposes a read-only/plan mode over ACP and GoshCoder declines
    /// write approval prompts where routed through ACP.
    ModeRequested(&'static str),
    /// Provider does not enforce read-only execution from outside the agent;
    /// GoshCoder retains the user's explicit permissions policy and discloses
    /// the limitation honestly.
    Unavailable(&'static str),
}

impl AuditReadOnlyEnforcement {
    pub const fn uses_read_only_permission(self) -> bool {
        matches!(self, Self::Enforced(_) | Self::ModeRequested(_))
    }

    pub const fn is_enforced(self) -> bool {
        matches!(self, Self::Enforced(_))
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Enforced(desc) | Self::ModeRequested(desc) | Self::Unavailable(desc) => desc,
        }
    }
}

/// Returns the truthful read-only audit enforcement posture for an external
/// coding-agent provider.
pub fn audit_read_only_enforcement(provider: &str) -> AuditReadOnlyEnforcement {
    match provider.trim().to_ascii_lowercase().as_str() {
        "codex-cli" => AuditReadOnlyEnforcement::Enforced(
            "Codex CLI official sandboxPolicy=readOnly + approvalPolicy=never",
        ),
        "claude-code" => AuditReadOnlyEnforcement::Enforced(
            "Claude Code official --tools read-only allow-list + --strict-mcp-config",
        ),
        "muse-code" => AuditReadOnlyEnforcement::Enforced(
            "Muse Code official :read-only permissionProfile + approvalMode=denyUnmatched",
        ),
        "copilot-cli" | "opencode" | "opencode-cli" | "kimi-cli" | "mistral-vibe" | "devin"
        | "devin-cli" | "grok-cli" | "grok-build" => AuditReadOnlyEnforcement::ModeRequested(
            "ACP read-only/plan mode requested where offered by the agent; write approvals declined",
        ),
        "antigravity" | "kiro-cli" => AuditReadOnlyEnforcement::Unavailable(
            "Provider does not guarantee external read-only enforcement; retaining user's explicit permissions policy (audit prompt read-only rule is advisory only)",
        ),
        _ => AuditReadOnlyEnforcement::Unavailable(
            "External read-only sandbox unavailable for this provider; retaining user's explicit permissions policy",
        ),
    }
}

/// What a session is opened with.
#[derive(Clone, Debug)]
pub struct Spec {
    pub cwd: PathBuf,
    /// The agent's model id; empty or `default` leaves the choice to it.
    pub model: String,
    pub role: Role,
    /// What it may do without asking. A consultation is always read-only.
    pub permissions: Permissions,
    /// An earlier session of this agent to continue.
    pub resume: Option<String>,
    /// Standing instructions for the session (a consultation's role).
    pub instructions: String,
    /// The user's own MCP servers, for the agent to run beside its own.
    /// Only ever given to the work itself, and only where it may act: a
    /// consultation gets none, and neither does work that may only read
    /// (the planning phase). A driver that does not take servers
    /// ([`Driver::takes_mcp_servers`]) gets none either. What is in them
    /// (`env`, headers) goes to the agent's process and nowhere else.
    pub mcp_servers: Vec<McpServer>,
}

/// An MCP server as the user set it up; see [`crate::mcp_config::Server`].
pub type McpServer = crate::mcp_config::Server;

impl Spec {
    /// The model to ask the agent for, if any.
    pub fn model_choice(&self) -> Option<&str> {
        let model = self.model.trim();
        (!model.is_empty() && model != DEFAULT_MODEL).then_some(model)
    }
}

/// The model id that means "whatever the agent is set up to use".
pub const DEFAULT_MODEL: &str = "default";

/// What a tool call does, in GoshCoder's own terms, where the agent's tool
/// is recognised. It titles the card and tells the advisor what changed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Activity {
    Shell {
        command: String,
    },
    Edit {
        path: String,
    },
    Write {
        path: String,
    },
    Read {
        path: String,
    },
    Search {
        pattern: String,
    },
    #[default]
    Other,
}

impl Activity {
    /// The name GoshCoder's own tool of that kind has.
    pub const fn local_name(&self) -> Option<&'static str> {
        match self {
            Self::Shell { .. } => Some("bash"),
            Self::Edit { .. } => Some("edit"),
            Self::Write { .. } => Some("write"),
            Self::Read { .. } => Some("read"),
            Self::Search { .. } => Some("grep"),
            Self::Other => None,
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Shell { command } => json!({"kind": "shell", "command": command}),
            Self::Edit { path } => json!({"kind": "edit", "path": path}),
            Self::Write { path } => json!({"kind": "write", "path": path}),
            Self::Read { path } => json!({"kind": "read", "path": path}),
            Self::Search { pattern } => json!({"kind": "search", "pattern": pattern}),
            Self::Other => json!({"kind": "other"}),
        }
    }
}

/// A tool call the agent began.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolStart {
    /// The agent's id for the call, unique in its session.
    pub id: String,
    /// The agent's name for the tool.
    pub name: String,
    pub arguments: BTreeMap<String, Value>,
    pub activity: Activity,
    /// The agent's own one-line description of the call, when it gives one.
    pub label: String,
}

/// How a tool call ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolEnd {
    pub id: String,
    /// What the agent shows for the result; replaces what streamed.
    pub output: String,
    pub is_error: bool,
    /// A unified diff of what an edit changed, when the agent reports one.
    pub diff: String,
    /// The agent moved the call to the background and went on: this is
    /// where its part in the turn ends, not how the command ended. Its real
    /// end, where the agent reports one, is an
    /// [`Event::BackgroundFinished`].
    pub background: bool,
}

/// One way to answer a request for approval.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    /// Whether choosing it lets the action run.
    pub allows: bool,
    /// What the choice grants beyond this once, in the agent's words.
    pub note: String,
    /// Whether a message to the model may accompany it.
    pub takes_feedback: bool,
}

/// One question the agent puts to the user.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub text: String,
    /// `(label, description)`.
    pub options: Vec<(String, String)>,
    pub multiple: bool,
}

/// One question's answer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Answer {
    pub question: String,
    /// Chosen option labels.
    pub selected: Vec<String>,
    /// What the user typed instead.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AskKind {
    Approval(Vec<Choice>),
    Questions(Vec<Question>),
}

/// Something the agent will not go on without: permission, or an answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub id: String,
    /// The tool call it is about, when the agent says.
    pub tool: Option<String>,
    /// One line: what is being asked.
    pub title: String,
    /// The command, path or host in full.
    pub detail: String,
    pub kind: AskKind,
    /// Whatever the driver needs to answer it.
    pub token: Value,
}

/// The answer to an [`Ask`].
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Choice {
        id: String,
        feedback: String,
    },
    Answers(Vec<Answer>),
    /// Nobody answered: decline.
    Dismissed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    /// The agent is not installed, or not where GoshCoder looks.
    NotInstalled,
    /// The agent says nobody is signed in.
    SignedOut,
    /// The plan's allowance is used up.
    Quota,
    /// The agent and GoshCoder did not understand each other.
    Protocol,
    /// Not now: the agent takes a new message when its turn is over.
    Later,
    /// The agent no longer has the session it was asked to continue.
    NoSession,
    Other,
}

/// Why something with an agent did not work, in words for the user.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Other, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Protocol, message)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Completed,
    Cancelled,
    Failed(Failure),
}

/// The end of a turn.
#[derive(Clone, Debug, PartialEq)]
pub struct Finish {
    pub outcome: Outcome,
    /// Token counts as the agent reported them; zero where it reported none.
    pub usage: llm::Usage,
}

impl Finish {
    pub fn failed(failure: Failure) -> Self {
        Self {
            outcome: Outcome::Failed(failure),
            usage: llm::Usage::default(),
        }
    }
}

/// What happens during a turn, in the order the agent reports it.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Text(String),
    Thinking(String),
    ToolStarted(ToolStart),
    ToolOutput {
        id: String,
        delta: String,
    },
    ToolFinished(ToolEnd),
    /// A call that was left running ([`ToolEnd::background`]) has ended:
    /// `id` is that call's, and the rest is how it ended. It may come in a
    /// later turn than the call, or between turns
    /// ([`Session::background`]).
    BackgroundFinished(ToolEnd),
    Asked(Ask),
    /// An [`Ask`] no longer needs an answer: it was given elsewhere or
    /// lapsed.
    Settled {
        id: String,
    },
    Notice(String),
    /// How many tokens the agent says the context of the model in use
    /// holds, where it says.
    Window(u64),
    /// Live context occupancy and effective window reported by the agent.
    Context(ContextUsage),
    /// Session-lifetime cumulative token counts reported by the agent, strictly
    /// distinct from active context occupancy and subscription allowance.
    SessionTokens(SessionTokens),
    Finished(Finish),
}

/// Cumulative token counts consumed during the current session as officially
/// reported by the agent or summed from reported completions. Never conflated
/// with active context occupancy or subscription allowance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SessionTokens {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
}

impl SessionTokens {
    pub fn is_empty(&self) -> bool {
        self.total == 0
            && self.input == 0
            && self.output == 0
            && self.reasoning == 0
            && self.cache_read == 0
            && self.cache_write == 0
    }

    pub fn effective_total(&self) -> u64 {
        if self.total > 0 {
            self.total
        } else {
            self.input
                .saturating_add(self.output)
                .saturating_add(self.reasoning)
                .saturating_add(self.cache_read)
                .saturating_add(self.cache_write)
        }
    }

    pub fn add_usage(&mut self, usage: &llm::Usage) {
        self.input = self.input.saturating_add(usage.input);
        self.output = self.output.saturating_add(usage.output);
        self.reasoning = self.reasoning.saturating_add(usage.reasoning.unwrap_or(0));
        self.cache_read = self.cache_read.saturating_add(usage.cache_read);
        self.cache_write = self.cache_write.saturating_add(usage.cache_write);
        let turn_total = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage
                .input
                .saturating_add(usage.output)
                .saturating_add(usage.cache_read)
                .saturating_add(usage.cache_write)
        };
        self.total = self.total.saturating_add(turn_total);
    }
}

/// Default age after which a cached allowance snapshot is rendered as stale.
pub const DEFAULT_ALLOWANCE_STALE_MS: i64 = 5 * 60 * 1_000;

/// Minimum interval between background allowance status refreshes per provider.
pub const ALLOWANCE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// One officially reported allowance or rate-limit window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AllowanceWindow {
    /// Short window label (e.g. `"5h"`, `"7d"`, `"window"`, `"weekly"`, `"requests"`, `"tokens"`).
    pub label: String,
    /// Optional model-specific quota pool name (e.g. `"Opus"`, `"Sonnet"`) when
    /// a provider reports separate per-model allowances alongside shared pools.
    pub pool: Option<String>,
    /// Official percentage used in `0.0..=100.0`, when reported.
    pub used_percent: Option<f64>,
    /// Official percentage remaining in `0.0..=100.0`, when reported or directly derived from `used_percent`.
    pub remaining_percent: Option<f64>,
    /// Official reset time formatted for display, when reported.
    pub resets_at: Option<String>,
    /// Absolute epoch milliseconds when this window resets, enabling live
    /// relative countdowns that never freeze after fetch time.
    pub resets_at_ms: Option<i64>,
    /// True when the provider explicitly reported this window as rate-limited or exhausted.
    pub rate_limited: bool,
}

impl AllowanceWindow {
    pub fn from_used_percent(
        label: impl Into<String>,
        used_percent: f64,
        resets_at: Option<String>,
        rate_limited: bool,
    ) -> Self {
        let used = used_percent.clamp(0.0, 100.0);
        let remaining = (100.0 - used).clamp(0.0, 100.0);
        Self {
            label: label.into(),
            pool: None,
            used_percent: Some(used),
            remaining_percent: Some(remaining),
            resets_at,
            resets_at_ms: None,
            rate_limited,
        }
    }

    pub fn from_remaining_percent(
        label: impl Into<String>,
        remaining_percent: f64,
        resets_at: Option<String>,
        rate_limited: bool,
    ) -> Self {
        let remaining = remaining_percent.clamp(0.0, 100.0);
        let used = (100.0 - remaining).clamp(0.0, 100.0);
        Self {
            label: label.into(),
            pool: None,
            used_percent: Some(used),
            remaining_percent: Some(remaining),
            resets_at,
            resets_at_ms: None,
            rate_limited,
        }
    }

    pub fn with_resets_at_ms(mut self, resets_at_ms: Option<i64>) -> Self {
        self.resets_at_ms = resets_at_ms;
        self
    }

    pub fn with_pool(mut self, pool: Option<String>) -> Self {
        self.pool = pool.and_then(|p| {
            let trimmed = p.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        self
    }

    /// Computes live countdown text from `resets_at_ms` relative to `now_ms`,
    /// falling back to the static `resets_at` string only when no timestamp was parsed.
    pub fn resets_display(&self, now_ms: i64) -> Option<String> {
        if let Some(ms) = self.resets_at_ms
            && ms > 0
            && now_ms > 0
        {
            return AllowanceSnapshot::format_reset_ms(ms, now_ms);
        }
        self.resets_at
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    /// True when `resets_at_ms` has already passed relative to `now_ms`.
    pub fn reset_has_passed(&self, now_ms: i64) -> bool {
        self.resets_at_ms
            .is_some_and(|ms| ms > 0 && now_ms > 0 && now_ms >= ms)
    }
}

/// Provenance of an [`AllowanceSnapshot`], keeping official subscription
/// allowance, rate-limit signals, and unavailable data strictly distinct.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AllowanceKind {
    /// Official subscription allowance / quota windows reported by the agent.
    Reported,
    /// Official rate-limit windows reported via protocol events or HTTP headers.
    RateLimits,
    /// Official interface does not expose subscription allowance information.
    #[default]
    Unavailable,
}

/// Official allowance or rate-limit snapshot for a provider/account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AllowanceSnapshot {
    pub provider: String,
    /// Opaque account/auth scope key so data from different accounts or auth
    /// sources is never combined.
    pub auth_scope: String,
    pub kind: AllowanceKind,
    pub plan_label: Option<String>,
    pub windows: Vec<AllowanceWindow>,
    pub note: Option<String>,
    /// Epoch milliseconds when this snapshot was last obtained (`0` if unavailable).
    pub fetched_at_ms: i64,
    /// Age threshold in milliseconds after which the snapshot is considered stale.
    pub stale_after_ms: i64,
}

impl AllowanceSnapshot {
    pub fn unavailable(provider: &str, note: impl Into<String>) -> Self {
        Self {
            provider: provider.to_owned(),
            auth_scope: String::new(),
            kind: AllowanceKind::Unavailable,
            plan_label: None,
            windows: Vec::new(),
            note: Some(note.into()),
            fetched_at_ms: 0,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        }
    }

    pub fn age_ms(&self, now_ms: i64) -> Option<u64> {
        if self.fetched_at_ms <= 0 || now_ms <= 0 {
            return None;
        }
        Some(now_ms.saturating_sub(self.fetched_at_ms).max(0) as u64)
    }

    pub fn is_stale(&self, now_ms: i64) -> bool {
        if self.kind == AllowanceKind::Unavailable || self.fetched_at_ms <= 0 {
            return false;
        }
        let threshold = if self.stale_after_ms > 0 {
            self.stale_after_ms
        } else {
            DEFAULT_ALLOWANCE_STALE_MS
        };
        now_ms.saturating_sub(self.fetched_at_ms) > threshold
    }

    pub fn any_rate_limited(&self) -> bool {
        self.windows.iter().any(|w| w.rate_limited)
    }

    /// Formats a future epoch timestamp (in milliseconds) as a concise relative
    /// duration (`in 42m`, `in 3h 15m`, `in 2d 4h`) without guessing local timezones.
    pub fn format_reset_ms(resets_at_ms: i64, now_ms: i64) -> Option<String> {
        if resets_at_ms <= 0 {
            return None;
        }
        let delta_ms = resets_at_ms - now_ms;
        if delta_ms <= 0 {
            return Some("now".to_owned());
        }
        let secs = (delta_ms / 1_000) as u64;
        if secs < 60 {
            Some("<1m".to_owned())
        } else if secs < 3_600 {
            Some(format!("in {}m", secs / 60))
        } else if secs < 86_400 {
            let h = secs / 3_600;
            let m = (secs % 3_600) / 60;
            if m == 0 {
                Some(format!("in {h}h"))
            } else {
                Some(format!("in {h}h {m}m"))
            }
        } else {
            let d = secs / 86_400;
            let h = (secs % 86_400) / 3_600;
            if h == 0 {
                Some(format!("in {d}d"))
            } else {
                Some(format!("in {d}d {h}h"))
            }
        }
    }

    /// Parses an epoch seconds/milliseconds or RFC3339 timestamp into epoch milliseconds.
    pub fn parse_reset_ms(value: &Value) -> Option<i64> {
        if let Some(n) = value.as_i64()
            && n > 0
        {
            return Some(if n > 10_000_000_000 { n } else { n * 1_000 });
        }
        if let Some(f) = value.as_f64()
            && f.is_finite()
            && f > 0.0
        {
            let n = f as i64;
            return Some(if n > 10_000_000_000 { n } else { n * 1_000 });
        }
        if let Some(s) = value.as_str() {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(n) = s.parse::<i64>()
                && n > 0
            {
                return Some(if n > 10_000_000_000 { n } else { n * 1_000 });
            }
            if let Ok(dt) =
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
            {
                let ms = (dt.unix_timestamp_nanos() / 1_000_000) as i64;
                if ms > 0 {
                    return Some(ms);
                }
            }
        }
        None
    }

    /// Formats an epoch seconds or milliseconds timestamp or ISO string into a
    /// concise reset string when valid.
    pub fn format_reset_value(value: &Value, now_ms: i64) -> Option<String> {
        if let Some(ms) = Self::parse_reset_ms(value) {
            return Self::format_reset_ms(ms, now_ms);
        }
        if let Some(s) = value.as_str() {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_owned());
            }
        }
        None
    }
}

pub fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

static ALLOWANCE_GLOBAL_REVISION: AtomicU64 = AtomicU64::new(0);

/// Cheap lock-free monotonic counter incremented whenever any driven agent's
/// cached allowance snapshot changes, letting the TUI redraw only on real updates.
pub fn allowance_revision() -> u64 {
    ALLOWANCE_GLOBAL_REVISION.load(Ordering::Acquire)
}

#[derive(Default)]
struct AllowanceState {
    snapshot: Option<AllowanceSnapshot>,
    revision: u64,
}

/// Thread-safe allowance cache with a monotonic revision counter.
///
/// Authoritative push events, quota errors, and auth-switch clears advance the
/// revision unconditionally. Background startup probes and in-flight status
/// refreshes capture [`Self::revision`] before sending their RPC and commit via
/// [`Self::set_if_unchanged`], so a delayed read can never overwrite a newer
/// live update or resurrect a cleared snapshot.
#[derive(Default)]
pub struct AllowanceSlot(Mutex<AllowanceState>);

impl AllowanceSlot {
    pub fn get(&self) -> Option<AllowanceSnapshot> {
        lock(&self.0).snapshot.clone()
    }

    pub fn revision(&self) -> u64 {
        lock(&self.0).revision
    }

    pub fn set(&self, snapshot: AllowanceSnapshot) {
        {
            let mut guard = lock(&self.0);
            guard.snapshot = Some(snapshot);
            guard.revision = guard.revision.wrapping_add(1);
            ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
        }
        // R24-P1-09: Record same-thread write so `update(|_| slot.set(...))` converges cleanly!
        bump_allowance_slot_tls_write(std::ptr::from_ref(self) as usize);
    }

    pub fn set_if_unchanged(&self, expected_revision: u64, snapshot: AllowanceSnapshot) -> bool {
        let updated = {
            let mut guard = lock(&self.0);
            if guard.revision != expected_revision {
                false
            } else {
                guard.snapshot = Some(snapshot);
                guard.revision = guard.revision.wrapping_add(1);
                ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
                true
            }
        };
        if updated {
            bump_allowance_slot_tls_write(std::ptr::from_ref(self) as usize);
        }
        updated
    }

    /// R22-P0-07 + R23-P1-10: Lock-free optimistic CAS update over `revision` so arbitrary
    /// caller closures NEVER execute while holding the slot mutex, AND tracks same-thread
    /// self-mutations so an unconditionally reentrant closure (`slot.update(|_| slot.clear())`)
    /// converges cleanly instead of livelocking!
    pub fn update(&self, mut f: impl FnMut(&mut Option<AllowanceSnapshot>)) {
        let key = std::ptr::from_ref(self) as usize;
        let mut self_mutated_retries = 0usize;
        let mut external_retries = 0usize;
        loop {
            let (mut snapshot, ver) = {
                let guard = lock(&self.0);
                (guard.snapshot.clone(), guard.revision)
            };
            let local_before = allowance_slot_tls_write_count(key);
            f(&mut snapshot);
            let local_after = allowance_slot_tls_write_count(key);
            let mut guard = lock(&self.0);
            if guard.revision == ver {
                guard.snapshot = snapshot;
                guard.revision = guard.revision.wrapping_add(1);
                ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
                drop(guard);
                bump_allowance_slot_tls_write(key);
                return;
            }
            drop(guard);
            if local_after != local_before {
                self_mutated_retries += 1;
                if self_mutated_retries >= 2 {
                    return;
                }
            } else {
                external_retries += 1;
                if external_retries >= 16 {
                    thread::yield_now();
                }
            }
        }
    }

    pub fn clear(&self) {
        let mut guard = lock(&self.0);
        guard.snapshot = None;
        guard.revision = guard.revision.wrapping_add(1);
        ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
        drop(guard);
        bump_allowance_slot_tls_write(std::ptr::from_ref(self) as usize);
    }
}

thread_local! {
    static ALLOWANCE_SLOT_TLS_WRITES: std::cell::RefCell<BTreeMap<usize, u64>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

fn allowance_slot_tls_write_count(key: usize) -> u64 {
    ALLOWANCE_SLOT_TLS_WRITES.with(|m| m.borrow().get(&key).copied().unwrap_or(0))
}

fn bump_allowance_slot_tls_write(key: usize) {
    ALLOWANCE_SLOT_TLS_WRITES.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
    });
}

// ---------------------------------------------------------------------------
// Coding-agent model identity resolution (GoshCoder 2.3.4)

static MODEL_IDENTITY_REVISION: AtomicU64 = AtomicU64::new(0);

/// Cheap lock-free monotonic counter incremented whenever any driven agent's
/// verified runtime model identity, billing account type, or effort clamping
/// updates. Lets the TUI redraw immediately on real changes without polling.
pub fn model_identity_revision() -> u64 {
    MODEL_IDENTITY_REVISION.load(Ordering::Acquire)
}

/// Signals that a driven agent's resolved model or billing identity changed.
pub fn bump_model_identity_revision() {
    MODEL_IDENTITY_REVISION.fetch_add(1, Ordering::Release);
}

/// Provenance of a coding agent's resolved underlying model identity.
///
/// Strictly distinguishes live runtime verification from official agent
/// configuration and unverified generic aliases (`default`, `opus`, etc.).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelIdentitySource {
    /// Confirmed directly from live agent runtime metadata / protocol frames
    /// (`thread/start`, `turn/started`, Claude `system/init` / `assistant.message.model`,
    /// Muse `session/start` / `session/modelChanged`, ACP `configOptions`).
    VerifiedRuntime,
    /// Discovered from the agent's official non-secret configuration or advertised
    /// catalog default (`~/.codex/config.toml`, `~/.claude/settings.json`,
    /// `~/.muse/settings.json`, official env vars, `model/list` default) before
    /// a live turn confirms it.
    ConfiguredAgent,
    /// Explicit non-alias model identifier configured in GoshCoder, not yet
    /// confirmed by a live runtime frame from the agent.
    ConfiguredExplicit,
    /// Generic alias (`default`, `opus`, `sonnet`, `haiku`, etc.) whose actual
    /// underlying model could not be verified from either runtime metadata or
    /// official agent configuration.
    #[default]
    Unverified,
}

impl ModelIdentitySource {
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::VerifiedRuntime)
    }

    /// Compact provenance tag appended to sidebar provider subtitles only when
    /// runtime identity is not yet verified.
    pub const fn compact_tag(self) -> Option<&'static str> {
        match self {
            Self::VerifiedRuntime => None,
            Self::ConfiguredAgent | Self::ConfiguredExplicit => Some("cfg"),
            Self::Unverified => Some("unverified"),
        }
    }

    /// Descriptive label for expanded sidebar and CLI diagnostics.
    pub const fn detail_label(self) -> &'static str {
        match self {
            Self::VerifiedRuntime => "verified runtime",
            Self::ConfiguredAgent => "agent config (unverified at runtime)",
            Self::ConfiguredExplicit => "configured model (unverified at runtime)",
            Self::Unverified => "unverified (no runtime or config metadata)",
        }
    }
}

/// Resolved underlying model identity, billing detail, and effective reasoning
/// effort for a coding agent target (e.g. `codex-cli/default` -> `gpt-6.3-astra`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedAgentIdentity {
    /// Model identifier requested by GoshCoder (e.g. `"default"`, `"opus"`, `"muse-wonder-full-1.0"`).
    pub requested_id: String,
    /// Underlying concrete model ID when known (e.g. `"gpt-6.3-astra"`, `"claude-opus-5-5-20260915"`).
    /// `None` when completely unverified — never fabricated or guessed.
    pub resolved_id: Option<String>,
    /// Official human display name reported by the agent (`displayName` / `label`), if any.
    pub official_display_name: Option<String>,
    /// Provenance distinguishing runtime-verified vs configured vs unverified identity.
    pub source: ModelIdentitySource,
    /// Official provider billing detail when known (e.g. `"ChatGPT subscription"`,
    /// `"OpenAI API key"`), overriding generic `"Agent sign-in"` when verified.
    pub billing_detail: Option<String>,
    /// Effective reasoning effort reported by the agent or configured in its
    /// official config (including provider-side clamping).
    pub effective_effort: Option<String>,
    /// If the provider clamped or ignored a requested reasoning level, records
    /// the originally requested level so the UI can surface the clamping.
    pub effort_clamped_from: Option<String>,
}

impl ResolvedAgentIdentity {
    /// Human-readable short engineer/model name suitable for prominent display
    /// in the Engineering Team sidebar and Provider Usage views.
    ///
    /// Never displays `"Default"` as a model name and never guesses version
    /// numbers for unverified aliases.
    pub fn display_model_name(&self) -> String {
        if let Some(raw) = self
            .resolved_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            return humanize_model_name(raw, self.official_display_name.as_deref());
        }
        let req = self.requested_id.trim();
        if req.is_empty() || is_generic_default_id(req) {
            return "Unverified model".to_owned();
        }
        humanize_model_name(req, self.official_display_name.as_deref())
    }

    /// Raw model identifier for expanded details and diagnostics.
    pub fn effective_id_or_requested(&self) -> &str {
        self.resolved_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| self.requested_id.trim())
    }
}

/// Normalizes a requested model identifier into a canonical lookup key for
/// runtime identity caches (`""` and `"default"` map to `"default"`).
pub fn normalize_requested_model_key(requested: &str) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_MODEL) {
        DEFAULT_MODEL.to_owned()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Returns true for generic catch-all model identifiers that carry no concrete
/// model identity on their own.
pub fn is_generic_default_id(model_id: &str) -> bool {
    let low = model_id.trim().to_ascii_lowercase();
    low.is_empty() || matches!(low.as_str(), "default" | "auto" | "latest")
}

/// Returns true for Claude Code / coding-agent short model aliases that resolve
/// dynamically to concrete versioned models at runtime or via official config.
pub fn is_model_alias(provider: &str, model_id: &str) -> bool {
    let low = model_id.trim().to_ascii_lowercase();
    if is_generic_default_id(&low) {
        return true;
    }
    if provider.eq_ignore_ascii_case("claude-code") {
        return matches!(
            low.as_str(),
            "opus" | "sonnet" | "haiku" | "opusplan" | "fable" | "best"
        );
    }
    false
}

/// Converts a concrete provider/model identifier (and optional official display
/// name) into a clean, compact engineer name without hardcoding any model
/// versions or vendor release catalogs.
///
/// Examples:
/// - `gpt-6.3-astra` -> `Astra 6.3`
/// - `gpt-5.4` -> `GPT-5.4`
/// - `gpt-5.4-mini` -> `GPT-5.4 Mini`
/// - `claude-opus-5-5-20260915` -> `Opus 5.5`
/// - `muse-wonder-full-1.0` -> `Wonder Full 1.0`
/// - `muse-ember-1.1` -> `Ember 1.1`
/// - `openrouter/google/gemini-neon` -> `Gemini Neon`
/// - `typesafe/jev-1.14-20261014` -> `Jev 1.14`
pub fn humanize_model_name(raw_id: &str, official_display: Option<&str>) -> String {
    if let Some(display) = official_display.map(str::trim).filter(|s| !s.is_empty())
        && !is_generic_default_id(display)
        && !display.contains('/')
        && display.contains(' ')
        && !display.chars().all(|c| c.is_ascii_lowercase() || c == ' ')
    {
        let stripped = display
            .strip_prefix("Claude ")
            .or_else(|| display.strip_prefix("Muse "))
            .unwrap_or(display)
            .trim();
        if !stripped.is_empty() {
            return stripped.to_owned();
        }
    }

    let raw = raw_id.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") {
        return "Off".to_owned();
    }
    if is_generic_default_id(raw) {
        return "Unverified model".to_owned();
    }
    // Strip leading provider path segments (`openrouter/google/gemini-neon` -> `gemini-neon`).
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    if is_generic_default_id(tail) {
        return "Unverified model".to_owned();
    }
    // Strip optional `:free` / `:thinking` / `@variant` suffixes when formatting short labels.
    let base = tail.split(':').next().unwrap_or(tail);
    let lower = base.to_ascii_lowercase();
    // Strip trailing YYYYMMDD date stamps like `-20261014` or `-20260915`.
    let cleaned = if let Some((prefix, suffix)) = lower.rsplit_once('-')
        && suffix.len() == 8
        && suffix.chars().all(|c| c.is_ascii_digit())
    {
        prefix
    } else {
        lower.as_str()
    };
    // Strip redundant vendor prefixes so distinctive model names take prominence.
    let stripped = cleaned
        .strip_prefix("claude-")
        .or_else(|| cleaned.strip_prefix("muse-"))
        .unwrap_or(cleaned);

    let raw_tokens: Vec<&str> = stripped
        .split(['-', '_'])
        .filter(|t| !t.is_empty())
        .collect();
    if raw_tokens.is_empty() {
        return tail.to_owned();
    }

    // Merge adjacent short numeric version tokens (`5`, `5` -> `5.5`; `6`, `3` -> `6.3`).
    let mut merged: Vec<String> = Vec::with_capacity(raw_tokens.len());
    let mut i = 0;
    while i < raw_tokens.len() {
        let tok = raw_tokens[i];
        if i + 1 < raw_tokens.len()
            && tok.len() <= 2
            && tok.chars().all(|c| c.is_ascii_digit())
            && raw_tokens[i + 1].len() <= 2
            && raw_tokens[i + 1].chars().all(|c| c.is_ascii_digit())
        {
            merged.push(format!("{tok}.{}", raw_tokens[i + 1]));
            i += 2;
            continue;
        }
        merged.push(tok.to_owned());
        i += 1;
    }

    // Algorithmic GPT family formatting:
    // - `gpt-<ver>-<codename>` where `<codename>` is a proper model name (not a
    //   generic size/tier modifier like mini/nano/pro/turbo/preview/codex) promotes
    //   the codename cleanly: e.g. `gpt-6.3-astra` -> `Astra 6.3`.
    // - Standard GPT versions render cleanly as `GPT-5.4`, `GPT-5.4 Mini`, `GPT-5.3 Codex`.
    if merged.first().map(String::as_str) == Some("gpt") && merged.len() >= 2 {
        let ver = &merged[1];
        let looks_like_version = ver.chars().next().is_some_and(|c| c.is_ascii_digit());
        if looks_like_version {
            if merged.len() == 2 {
                return format!("GPT-{ver}");
            }
            let third = merged[2].as_str();
            let is_generic_modifier = matches!(
                third,
                "mini"
                    | "nano"
                    | "micro"
                    | "turbo"
                    | "pro"
                    | "preview"
                    | "latest"
                    | "fast"
                    | "lite"
                    | "high"
                    | "low"
                    | "medium"
                    | "max"
                    | "codex"
                    | "chat"
                    | "realtime"
                    | "audio"
                    | "instruct"
                    | "oss"
                    | "spark"
            ) || third.chars().next().is_some_and(|c| c.is_ascii_digit());
            if !is_generic_modifier {
                let mut out = vec![title_case_token(third), ver.clone()];
                for extra in &merged[3..] {
                    out.push(title_case_token(extra));
                }
                return out.join(" ");
            }
            let mut out = vec![format!("GPT-{ver}")];
            for extra in &merged[2..] {
                out.push(title_case_token(extra));
            }
            return out.join(" ");
        }
    }

    merged
        .iter()
        .map(|tok| title_case_token(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn title_case_token(tok: &str) -> String {
    if tok.eq_ignore_ascii_case("gpt") {
        return "GPT".to_owned();
    }
    if tok.eq_ignore_ascii_case("glm") {
        return "GLM".to_owned();
    }
    // Preserve OpenAI reasoning family lowercase `o` (`o1`, `o3`, `o4`).
    if tok.len() == 2 && tok.starts_with('o') && tok.as_bytes()[1].is_ascii_digit() {
        return tok.to_owned();
    }
    let mut chars = tok.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Official non-secret agent configuration readers (never read credentials)

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CodexTomlConfig {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub billing_hint: Option<String>,
}

/// Parses non-secret model and reasoning settings from Codex's official
/// `config.toml` (`model`, `model_reasoning_effort`, active `profile` ->
/// `[profiles.<name>]`, and `forced_login_method` / `preferred_auth_method`).
///
/// Never reads credentials, tokens, or auth files.
pub fn parse_codex_config_toml(content: &str) -> CodexTomlConfig {
    let mut top_model: Option<String> = None;
    let mut top_effort: Option<String> = None;
    let mut top_profile: Option<String> = None;
    let mut top_auth_method: Option<String> = None;
    let mut profiles: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    let mut current_section = String::new();

    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
            current_section = line[1..line.len() - 1].trim().to_owned();
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"').trim_matches('\'');
        let Some(val) = parse_toml_string(raw_val.trim()) else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        if current_section.is_empty() {
            match key {
                "model" => top_model = Some(val),
                "model_reasoning_effort" => top_effort = Some(val),
                "profile" => top_profile = Some(val),
                "forced_login_method" | "preferred_auth_method" => top_auth_method = Some(val),
                _ => {}
            }
        } else if let Some(rest) = current_section.strip_prefix("profiles.") {
            let prof_name = rest.trim().trim_matches('"').trim_matches('\'').to_owned();
            if !prof_name.is_empty() {
                let entry = profiles.entry(prof_name).or_insert((None, None));
                match key {
                    "model" => entry.0 = Some(val),
                    "model_reasoning_effort" => entry.1 = Some(val),
                    _ => {}
                }
            }
        }
    }

    let (prof_model, prof_effort) = top_profile
        .as_deref()
        .and_then(|name| profiles.get(name))
        .cloned()
        .unwrap_or((None, None));
    let billing_hint = top_auth_method.as_deref().and_then(|method| {
        match method.trim().to_ascii_lowercase().as_str() {
            "chatgpt" => Some("ChatGPT subscription".to_owned()),
            "api" | "apikey" | "api_key" => Some("OpenAI API key".to_owned()),
            _ => None,
        }
    });
    CodexTomlConfig {
        model: prof_model.or(top_model),
        reasoning_effort: prof_effort.or(top_effort),
        billing_hint,
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &line[..idx];
        }
    }
    line
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                match next {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            } else {
                out.push(ch);
            }
        }
        return Some(out.trim().to_owned());
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return Some(trimmed[1..trimmed.len() - 1].trim().to_owned());
    }
    None
}

#[derive(Clone, Debug, Default)]
struct ClaudeSettingsConfig {
    model: Option<String>,
    default_opus: Option<String>,
    default_sonnet: Option<String>,
    default_haiku: Option<String>,
    effort_level: Option<String>,
}

fn home_dir_from(lookup: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|key| lookup(key).filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from)
}

fn read_small_text_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn read_codex_config(
    cwd: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> CodexTomlConfig {
    let mut paths = Vec::new();
    if let Some(codex_home) = lookup("CODEX_HOME").filter(|v| !v.trim().is_empty()) {
        paths.push(PathBuf::from(codex_home.trim()).join("config.toml"));
    } else if let Some(home) = home_dir_from(lookup) {
        paths.push(home.join(".codex").join("config.toml"));
    }
    if let Some(dir) = cwd {
        paths.push(dir.join(".codex").join("config.toml"));
    }
    let mut merged = CodexTomlConfig::default();
    for path in paths {
        if let Some(text) = read_small_text_file(&path) {
            let parsed = parse_codex_config_toml(&text);
            if parsed.model.is_some() {
                merged.model = parsed.model;
            }
            if parsed.reasoning_effort.is_some() {
                merged.reasoning_effort = parsed.reasoning_effort;
            }
            if parsed.billing_hint.is_some() {
                merged.billing_hint = parsed.billing_hint;
            }
        }
    }
    merged
}

fn read_claude_config(
    cwd: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> ClaudeSettingsConfig {
    let mut cfg = ClaudeSettingsConfig::default();
    let mut paths = Vec::new();
    if let Some(dir) = lookup("CLAUDE_CONFIG_DIR").filter(|v| !v.trim().is_empty()) {
        paths.push(PathBuf::from(dir.trim()).join("settings.json"));
    } else if let Some(home) = home_dir_from(lookup) {
        paths.push(home.join(".claude").join("settings.json"));
    }
    if let Some(dir) = cwd {
        paths.push(dir.join(".claude").join("settings.json"));
        paths.push(dir.join(".claude").join("settings.local.json"));
    }
    for path in paths {
        let Some(text) = read_small_text_file(&path) else {
            continue;
        };
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(m) = root
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.model = Some(m.to_owned());
        }
        if let Some(e) = root
            .get("effortLevel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.effort_level = Some(e.to_owned());
        }
        if let Some(Value::Object(env_obj)) = root.get("env") {
            let env_str = |k: &str| {
                env_obj
                    .get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            if let Some(m) = env_str("ANTHROPIC_MODEL") {
                cfg.model = Some(m);
            }
            if let Some(m) = env_str("ANTHROPIC_DEFAULT_OPUS_MODEL") {
                cfg.default_opus = Some(m);
            }
            if let Some(m) = env_str("ANTHROPIC_DEFAULT_SONNET_MODEL") {
                cfg.default_sonnet = Some(m);
            }
            if let Some(m) = env_str("ANTHROPIC_DEFAULT_HAIKU_MODEL") {
                cfg.default_haiku = Some(m);
            }
            if let Some(e) = env_str("CLAUDE_CODE_EFFORT_LEVEL") {
                cfg.effort_level = Some(e);
            }
        }
    }
    // Process environment overrides settings files, matching Claude Code precedence.
    let env_opt = |k: &str| {
        lookup(k)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(m) = env_opt("ANTHROPIC_MODEL") {
        cfg.model = Some(m);
    }
    if let Some(m) = env_opt("ANTHROPIC_DEFAULT_OPUS_MODEL") {
        cfg.default_opus = Some(m);
    }
    if let Some(m) = env_opt("ANTHROPIC_DEFAULT_SONNET_MODEL") {
        cfg.default_sonnet = Some(m);
    }
    if let Some(m) = env_opt("ANTHROPIC_DEFAULT_HAIKU_MODEL") {
        cfg.default_haiku = Some(m);
    }
    if let Some(e) = env_opt("CLAUDE_CODE_EFFORT_LEVEL") {
        cfg.effort_level = Some(e);
    }
    cfg
}

fn read_muse_config(cwd: Option<&Path>, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut paths = Vec::new();
    if let Some(dir) = lookup("MUSE_HOME").filter(|v| !v.trim().is_empty()) {
        paths.push(PathBuf::from(dir.trim()).join("settings.json"));
    } else if let Some(home) = home_dir_from(lookup) {
        paths.push(home.join(".config").join("muse").join("settings.json"));
        paths.push(home.join(".muse").join("settings.json"));
    }
    if let Some(dir) = cwd {
        paths.push(dir.join(".muse").join("settings.json"));
    }
    let mut model = None;
    for path in paths {
        let Some(text) = read_small_text_file(&path) else {
            continue;
        };
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for key in ["modelId", "model", "defaultModel", "default_model"] {
            if let Some(m) = root
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_generic_default_id(s))
            {
                model = Some(m.to_owned());
                break;
            }
        }
    }
    model
}

/// Resolves a coding agent's model identity from official non-secret agent
/// configuration and environment variables (zero subprocesses, zero API calls,
/// zero caching so callers with synthetic environments get immediate results).
pub fn resolve_agent_model_identity_with_env(
    provider: &str,
    requested_model: &str,
    cwd: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> ResolvedAgentIdentity {
    let prov = provider.trim().to_ascii_lowercase();
    let req = requested_model.trim();
    let requested_id = if req.is_empty() {
        DEFAULT_MODEL.to_owned()
    } else {
        req.to_owned()
    };

    match prov.as_str() {
        "codex-cli" => {
            let cfg = read_codex_config(cwd, lookup);
            if is_generic_default_id(&requested_id) {
                if let Some(model) = cfg.model.filter(|m| !is_generic_default_id(m)) {
                    return ResolvedAgentIdentity {
                        requested_id,
                        resolved_id: Some(model),
                        official_display_name: None,
                        source: ModelIdentitySource::ConfiguredAgent,
                        billing_detail: cfg.billing_hint,
                        effective_effort: cfg.reasoning_effort,
                        effort_clamped_from: None,
                    };
                }
                return ResolvedAgentIdentity {
                    requested_id,
                    resolved_id: None,
                    official_display_name: None,
                    source: ModelIdentitySource::Unverified,
                    billing_detail: cfg.billing_hint,
                    effective_effort: cfg.reasoning_effort,
                    effort_clamped_from: None,
                };
            }
            ResolvedAgentIdentity {
                requested_id: requested_id.clone(),
                resolved_id: Some(requested_id),
                official_display_name: None,
                source: ModelIdentitySource::ConfiguredExplicit,
                billing_detail: cfg.billing_hint,
                effective_effort: cfg.reasoning_effort,
                effort_clamped_from: None,
            }
        }
        "claude-code" => {
            let cfg = read_claude_config(cwd, lookup);
            let resolve_alias = |alias: &str| -> Option<String> {
                match alias.trim().to_ascii_lowercase().as_str() {
                    "opus" | "opusplan" => cfg.default_opus.clone(),
                    "sonnet" => cfg.default_sonnet.clone(),
                    "haiku" => cfg.default_haiku.clone(),
                    _ => None,
                }
            };
            if is_generic_default_id(&requested_id) {
                if let Some(configured) = cfg.model.clone() {
                    let concrete = if is_model_alias("claude-code", &configured) {
                        resolve_alias(&configured)
                    } else {
                        Some(configured.clone())
                    };
                    if let Some(model) = concrete.filter(|m| !is_generic_default_id(m)) {
                        return ResolvedAgentIdentity {
                            requested_id,
                            resolved_id: Some(model),
                            official_display_name: None,
                            source: ModelIdentitySource::ConfiguredAgent,
                            billing_detail: None,
                            effective_effort: cfg.effort_level,
                            effort_clamped_from: None,
                        };
                    }
                    // Settings explicitly points to an alias (e.g. `"opus"`), but no
                    // pinned version env var is set -> surface the alias honestly as unverified.
                    return ResolvedAgentIdentity {
                        requested_id: configured,
                        resolved_id: None,
                        official_display_name: None,
                        source: ModelIdentitySource::Unverified,
                        billing_detail: None,
                        effective_effort: cfg.effort_level,
                        effort_clamped_from: None,
                    };
                }
                return ResolvedAgentIdentity {
                    requested_id,
                    resolved_id: None,
                    official_display_name: None,
                    source: ModelIdentitySource::Unverified,
                    billing_detail: None,
                    effective_effort: cfg.effort_level,
                    effort_clamped_from: None,
                };
            }
            if is_model_alias("claude-code", &requested_id) {
                if let Some(pinned) = resolve_alias(&requested_id) {
                    return ResolvedAgentIdentity {
                        requested_id,
                        resolved_id: Some(pinned),
                        official_display_name: None,
                        source: ModelIdentitySource::ConfiguredAgent,
                        billing_detail: None,
                        effective_effort: cfg.effort_level,
                        effort_clamped_from: None,
                    };
                }
                return ResolvedAgentIdentity {
                    requested_id,
                    resolved_id: None,
                    official_display_name: None,
                    source: ModelIdentitySource::Unverified,
                    billing_detail: None,
                    effective_effort: cfg.effort_level,
                    effort_clamped_from: None,
                };
            }
            ResolvedAgentIdentity {
                requested_id: requested_id.clone(),
                resolved_id: Some(requested_id),
                official_display_name: None,
                source: ModelIdentitySource::ConfiguredExplicit,
                billing_detail: None,
                effective_effort: cfg.effort_level,
                effort_clamped_from: None,
            }
        }
        "muse-code" => {
            if is_generic_default_id(&requested_id) {
                if let Some(model) = read_muse_config(cwd, lookup) {
                    return ResolvedAgentIdentity {
                        requested_id,
                        resolved_id: Some(model),
                        official_display_name: None,
                        source: ModelIdentitySource::ConfiguredAgent,
                        billing_detail: None,
                        effective_effort: None,
                        effort_clamped_from: None,
                    };
                }
                return ResolvedAgentIdentity {
                    requested_id,
                    resolved_id: None,
                    official_display_name: None,
                    source: ModelIdentitySource::Unverified,
                    billing_detail: None,
                    effective_effort: None,
                    effort_clamped_from: None,
                };
            }
            ResolvedAgentIdentity {
                requested_id: requested_id.clone(),
                resolved_id: Some(requested_id),
                official_display_name: None,
                source: ModelIdentitySource::ConfiguredExplicit,
                billing_detail: None,
                effective_effort: None,
                effort_clamped_from: None,
            }
        }
        _ => {
            if is_generic_default_id(&requested_id) {
                ResolvedAgentIdentity {
                    requested_id,
                    resolved_id: None,
                    official_display_name: None,
                    source: ModelIdentitySource::Unverified,
                    billing_detail: None,
                    effective_effort: None,
                    effort_clamped_from: None,
                }
            } else {
                ResolvedAgentIdentity {
                    requested_id: requested_id.clone(),
                    resolved_id: Some(requested_id),
                    official_display_name: None,
                    source: ModelIdentitySource::ConfiguredExplicit,
                    billing_detail: None,
                    effective_effort: None,
                    effort_clamped_from: None,
                }
            }
        }
    }
}

/// Short-TTL cache for live TUI config resolution so 30 FPS rendering never
/// hammers the filesystem while still detecting external config file edits
/// automatically within ~1 second.
struct ConfigIdentityCache {
    entries: BTreeMap<(String, String, PathBuf), (Instant, ResolvedAgentIdentity)>,
}

const CONFIG_IDENTITY_TTL: Duration = Duration::from_secs(1);
const MAX_CONFIG_IDENTITY_ENTRIES: usize = 64;

fn config_identity_cache() -> &'static Mutex<ConfigIdentityCache> {
    static CACHE: OnceLock<Mutex<ConfigIdentityCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ConfigIdentityCache {
            entries: BTreeMap::new(),
        })
    })
}

/// Resolves a coding agent's model identity from official non-secret agent
/// configuration and the live process environment, bounded by a 1-second TTL
/// cache so UI rendering stays allocation-light while automatically picking up
/// external configuration edits.
pub fn resolve_agent_model_identity(
    provider: &str,
    requested_model: &str,
    cwd: Option<&Path>,
) -> ResolvedAgentIdentity {
    let key = (
        provider.trim().to_ascii_lowercase(),
        requested_model.trim().to_owned(),
        cwd.map(Path::to_path_buf).unwrap_or_default(),
    );
    let now = Instant::now();
    {
        let cache = lock(config_identity_cache());
        if let Some((at, cached)) = cache.entries.get(&key)
            && now.saturating_duration_since(*at) < CONFIG_IDENTITY_TTL
        {
            return cached.clone();
        }
    }
    let resolved = resolve_agent_model_identity_with_env(provider, requested_model, cwd, &|k| {
        std::env::var(k).ok()
    });
    let mut cache = lock(config_identity_cache());
    if cache.entries.len() >= MAX_CONFIG_IDENTITY_ENTRIES && !cache.entries.contains_key(&key) {
        cache.entries.clear();
    }
    cache.entries.insert(key, (now, resolved.clone()));
    resolved
}

/// Active context occupancy as reported by a coding agent, distinct from
/// transcript-based estimation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ContextOccupancy {
    /// The agent has not reported a live occupancy figure yet.
    #[default]
    Unreported,
    /// The agent reported this active context occupancy in tokens.
    Measured(u64),
    /// The agent compacted its context, invalidating earlier occupancy
    /// figures, and has not yet reported a post-compaction token count.
    UnknownAfterCompaction,
}

/// Live context occupancy and effective context-window size reported by an
/// agent session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextUsage {
    pub occupancy: ContextOccupancy,
    pub window: Option<u64>,
}

/// Reads the latest context usage a session has observed from its agent,
/// including notifications arriving mid-turn or between turns.
pub trait LiveContext: Send + Sync {
    fn context(&self) -> ContextUsage;
}

/// The ends of calls a session left running, reported while no turn was
/// open ([`Session::background`]).
pub trait BackgroundEnds: Send + Sync {
    /// Takes what has been reported since this was last asked.
    fn take(&self) -> Vec<ToolEnd>;

    /// Reports that the underlying agent or session closed and will never
    /// deliver further background completions.
    fn closed(&self) -> Option<Failure> {
        None
    }
}

/// A [`Sink`] that knows whether anything has been said through it.
struct Marked<'a> {
    sink: &'a mut dyn Sink,
    any: bool,
}

impl Sink for Marked<'_> {
    fn text(&mut self, delta: &str) -> Result<(), String> {
        self.any |= !delta.is_empty();
        self.sink.text(delta)
    }

    fn thinking(&mut self, delta: &str) -> Result<(), String> {
        self.sink.thinking(delta)
    }

    fn tool(
        &mut self,
        id: &str,
        name: &str,
        arguments: BTreeMap<String, Value>,
    ) -> Result<(), String> {
        self.any = true;
        self.sink.tool(id, name, arguments)
    }

    fn usage(&mut self, usage: llm::Usage) {
        self.sink.usage(usage);
    }
}

/// What can be done to a running turn.
pub trait Control: Send + Sync {
    fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure>;
    /// Asks the agent to stop the turn.
    fn interrupt(&self) -> Result<(), Failure>;
    /// Adds a message to the running turn.
    fn steer(&self, text: &str) -> Result<(), Failure>;
}

/// A turn in progress.
pub struct Running {
    /// Ends with [`Event::Finished`]; a channel that closes without one is a
    /// lost agent.
    pub events: Receiver<Event>,
    pub control: Arc<dyn Control>,
}

/// One conversation with an agent.
pub trait Session: Send {
    /// The agent's id for it, kept so a later GoshCoder session can continue.
    fn id(&self) -> String;
    /// Sends one message and starts the turn. `effort` is a reasoning level
    /// in GoshCoder's vocabulary, empty for the agent's default.
    fn send(&mut self, text: &str, effort: &str) -> Result<Running, Failure>;
    /// Whether the session takes pictures with a message.
    fn takes_images(&self) -> bool {
        false
    }
    /// Whether the agent itself holds a session that may only read to
    /// reading. One that does not is told to, and what it asks to do is
    /// refused, but what it does without asking cannot be stopped from
    /// outside it; the user is told so.
    fn holds_to_reading(&self) -> bool {
        true
    }
    /// [`Self::send`] with the pictures that came with the message, in the
    /// form the agent's interface has for them. Called only for a session
    /// that [`Self::takes_images`].
    fn send_with(
        &mut self,
        text: &str,
        _images: &[llm::ImageContent],
        effort: &str,
    ) -> Result<Running, Failure> {
        self.send(text, effort)
    }
    /// Changes what the session may do without asking, between turns,
    /// keeping the conversation. `Ok(false)` when the agent cannot do that
    /// to a session that exists: the caller opens another one.
    fn set_permissions(&mut self, _permissions: Permissions) -> Result<bool, Failure> {
        Ok(false)
    }
    /// [`Self::set_permissions`] for a session of a driver that takes MCP
    /// servers: `servers` are the ones that go with `permissions`, which is
    /// none for a session that may only read. Called when either differs
    /// from what the session has. `Ok(false)` when the agent cannot give a
    /// session that exists other servers: the caller opens another one.
    fn set_permissions_with(
        &mut self,
        permissions: Permissions,
        _servers: &[McpServer],
    ) -> Result<bool, Failure> {
        self.set_permissions(permissions)
    }
    /// Which of the MCP servers it was opened with the agent was not given,
    /// each with why in a few words (`files (it takes no HTTP servers)`),
    /// for the user to be told.
    fn mcp_left_out(&self) -> Vec<String> {
        Vec::new()
    }
    /// Has the agent compact its own context, as a turn of its own.
    /// `instructions` say what to keep, for an agent that takes them
    /// ([`Driver::compaction_takes_instructions`]). `Ok(None)` when the
    /// agent has no request for compacting.
    fn compact(&mut self, _instructions: &str) -> Result<Option<Running>, Failure> {
        Ok(None)
    }
    /// Where the ends of calls this session left running are kept when they
    /// are reported with no turn open to say them in. `None` for an agent
    /// that does not report such ends at all: what it leaves running is
    /// known to have started, and no more.
    fn background(&self) -> Option<Arc<dyn BackgroundEnds>> {
        None
    }
    /// Live context usage reported by this session outside or during a turn.
    fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
        None
    }
    /// Ends it, stopping whatever runs.
    fn close(&mut self);
}

/// One kind of agent.
pub trait Driver: Send + Sync {
    /// The catalog provider its models belong to.
    fn provider(&self) -> &'static str;
    /// The prefix its tool calls are recorded under, ending in `_`.
    fn prefix(&self) -> &'static str;
    /// Its name in a sentence.
    fn name(&self) -> &'static str;
    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure>;
    /// Stops any process of the agent's that no session is using. Called
    /// after sessions were put to rest for sitting unused: an agent's
    /// program is often hundreds of megabytes of someone's memory, and one
    /// the user moved on from should not keep it.
    fn rest(&self) {}
    /// Whether its compaction can be told what to keep.
    fn compaction_takes_instructions(&self) -> bool {
        false
    }
    /// Whether a session can be given MCP servers ([`Spec::mcp_servers`])
    /// in a way the agent's vendor documents. An agent that cannot uses
    /// the servers set up in the agent itself, and the user is told so.
    fn takes_mcp_servers(&self) -> bool {
        false
    }
    /// Cached subscription allowance or rate-limit snapshot last reported
    /// through this agent's official interface. Must never block or spawn.
    fn allowance(&self) -> Option<AllowanceSnapshot> {
        None
    }
    /// Whether this driver supports an official active allowance refresh
    /// request on an already-running connection.
    fn supports_allowance_refresh(&self) -> bool {
        false
    }
    /// Refreshes allowance over an already-running official connection, if
    /// one is active. Must never spawn a new agent process just to poll.
    fn refresh_allowance(
        &self,
        _cancellation: &agent::CancellationToken,
    ) -> Option<AllowanceSnapshot> {
        self.allowance()
    }
    /// Clears cached allowance state (for example on account or auth change).
    fn clear_allowance(&self) {}
    /// Resolves the actual underlying model identity, official billing detail,
    /// and effective reasoning effort for `requested_model` using verified
    /// runtime metadata or official non-secret agent configuration. Must never
    /// block, spawn a subprocess, or make a billable inference request.
    fn resolve_model_identity(
        &self,
        requested_model: &str,
        cwd: Option<&Path>,
    ) -> ResolvedAgentIdentity {
        resolve_agent_model_identity(self.provider(), requested_model, cwd)
    }
}

// ---------------------------------------------------------------------------
// Asking the user

/// Puts an [`Ask`] to the user and returns their answer. It may block; it
/// must return when `cancellation` is cancelled.
pub type Asker = Arc<dyn Fn(&Ask, &agent::CancellationToken) -> Reply + Send + Sync>;

/// One thing shown to the user at a time: a line, the detail, and the ways
/// to answer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Prompt {
    pub id: u64,
    pub title: String,
    pub detail: String,
    /// `(label, description, value)`.
    pub options: Vec<(String, String, String)>,
    /// Whether typing something else is an answer too.
    pub free_text: bool,
    pub placeholder: String,
}

/// Where a fullscreen interface collects what agents ask: the asking thread
/// waits here while the interface shows one [`Prompt`] at a time and hands
/// back what was chosen.
#[derive(Default)]
pub struct Desk {
    state: Mutex<DeskState>,
    changed: Condvar,
}

#[derive(Default)]
struct DeskState {
    next: u64,
    waiting: Vec<Prompt>,
    answers: BTreeMap<u64, Option<String>>,
}

impl Desk {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The prompt to show now, if any.
    pub fn current(&self) -> Option<Prompt> {
        lock(&self.state).waiting.first().cloned()
    }

    /// The user's answer to the prompt: an option's value, what they typed,
    /// or `None` for a dismissal.
    pub fn submit(&self, id: u64, answer: Option<String>) {
        let mut state = lock(&self.state);
        if let Some(index) = state.waiting.iter().position(|prompt| prompt.id == id) {
            state.waiting.remove(index);
            state.answers.insert(id, answer);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Shows one prompt and waits for its answer.
    fn put(&self, mut prompt: Prompt, cancellation: &agent::CancellationToken) -> Option<String> {
        let id = {
            let mut state = lock(&self.state);
            state.next += 1;
            prompt.id = state.next;
            state.waiting.push(prompt);
            state.next
        };
        let mut state = lock(&self.state);
        loop {
            if let Some(answer) = state.answers.remove(&id) {
                return answer;
            }
            if cancellation.is_cancelled() {
                state.waiting.retain(|prompt| prompt.id != id);
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, TICK)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
    }

    /// An [`Asker`] that goes through this desk.
    pub fn asker(self: &Arc<Self>) -> Asker {
        let desk = Arc::clone(self);
        Arc::new(move |ask, cancellation| answer_with(ask, |prompt| desk.put(prompt, cancellation)))
    }
}

/// Turns an [`Ask`] into prompts, one at a time, and their answers into a
/// [`Reply`]. `show` returns an option's value, typed text, or `None` when
/// the prompt was dismissed.
pub fn answer_with(ask: &Ask, mut show: impl FnMut(Prompt) -> Option<String>) -> Reply {
    match &ask.kind {
        AskKind::Approval(choices) => {
            let takes_note = choices
                .iter()
                .any(|choice| !choice.allows && choice.takes_feedback);
            let prompt = Prompt {
                id: 0,
                title: ask.title.clone(),
                detail: ask.detail.clone(),
                options: choices
                    .iter()
                    .map(|choice| (choice.label.clone(), choice.note.clone(), choice.id.clone()))
                    .collect(),
                // Typed text is guidance for the model with a refusal.
                free_text: takes_note,
                placeholder: if takes_note {
                    "choose, or type what to do instead (declines with that note) · esc cancels"
                        .to_owned()
                } else {
                    String::new()
                },
            };
            match show(prompt) {
                None => Reply::Dismissed,
                Some(value) => match choices.iter().find(|choice| choice.id == value) {
                    Some(choice) => Reply::Choice {
                        id: choice.id.clone(),
                        feedback: String::new(),
                    },
                    // Not an option: the user's own words, with a refusal.
                    None => match choices
                        .iter()
                        .find(|choice| !choice.allows && choice.takes_feedback)
                    {
                        Some(choice) => Reply::Choice {
                            id: choice.id.clone(),
                            feedback: value,
                        },
                        None => Reply::Dismissed,
                    },
                },
            }
        }
        AskKind::Questions(questions) => {
            let mut answers = Vec::new();
            for question in questions {
                let title = if question.header.is_empty() {
                    ask.title.clone()
                } else {
                    question.header.clone()
                };
                let prompt = Prompt {
                    id: 0,
                    title,
                    detail: question.text.clone(),
                    options: question
                        .options
                        .iter()
                        .map(|(label, description)| {
                            (label.clone(), description.clone(), label.clone())
                        })
                        .collect(),
                    free_text: true,
                    placeholder: if question.multiple {
                        "choose one, or type several separated by commas, or your own answer · esc cancels"
                            .to_owned()
                    } else {
                        "choose, or type your own answer · esc cancels".to_owned()
                    },
                };
                let Some(value) = show(prompt) else {
                    return Reply::Dismissed;
                };
                answers.push(question_answer(question, &value));
            }
            Reply::Answers(answers)
        }
    }
}

/// Reads what the user gave for one question: option labels when every part
/// names one, otherwise their own words.
fn question_answer(question: &Question, value: &str) -> Answer {
    let label = |text: &str| {
        question
            .options
            .iter()
            .map(|(label, _)| label)
            .find(|label| label.eq_ignore_ascii_case(text.trim()))
            .cloned()
    };
    let mut answer = Answer {
        question: question.id.clone(),
        ..Answer::default()
    };
    if let Some(one) = label(value) {
        answer.selected.push(one);
        return answer;
    }
    if question.multiple {
        let parts = value
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let labels = parts
            .iter()
            .filter_map(|part| label(part))
            .collect::<Vec<_>>();
        if !parts.is_empty() && labels.len() == parts.len() {
            answer.selected = labels;
            return answer;
        }
    }
    answer.text = value.trim().to_owned();
    answer
}

/// What is answered when nobody is there, or nobody may be asked.
fn decline(ask: &Ask, reason: &str) -> Reply {
    match &ask.kind {
        AskKind::Approval(choices) => {
            choices
                .iter()
                .find(|choice| !choice.allows)
                .map_or(Reply::Dismissed, |choice| Reply::Choice {
                    id: choice.id.clone(),
                    feedback: if choice.takes_feedback {
                        reason.to_owned()
                    } else {
                        String::new()
                    },
                })
        }
        AskKind::Questions(_) => Reply::Dismissed,
    }
}

// ---------------------------------------------------------------------------
// The reply as it is assembled

/// Where [`Bridge::run`] writes one assistant message: the provider layer's
/// stream emitter in production.
pub trait Sink {
    fn text(&mut self, delta: &str) -> Result<(), String>;
    fn thinking(&mut self, delta: &str) -> Result<(), String>;
    fn tool(
        &mut self,
        id: &str,
        name: &str,
        arguments: BTreeMap<String, Value>,
    ) -> Result<(), String>;
    fn usage(&mut self, usage: llm::Usage);
}

/// How one call to [`Bridge::run`] ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Step {
    /// The agent made tool calls; the turn goes on once they are reported.
    Tools,
    /// The agent's turn is over.
    Done,
}

/// Why [`Bridge::run`] produced no usable message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Stop {
    Cancelled,
    Failed(String),
}

// ---------------------------------------------------------------------------
// One turn, as everyone waiting on it sees it

struct ToolState {
    start: ToolStart,
    output: String,
    end: Option<ToolEnd>,
    /// Whether it has been returned to the agent loop as a tool call.
    handed: bool,
    /// R26-P1-10: Unique bridge-local call ID assigned when published into `Bridge.calls`.
    published_id: Option<String>,
}

/// One stretch of what the agent produced, in the order it produced it.
enum Piece {
    Text(String),
    Thinking(String),
    /// A tool call, by its place in [`TurnState::tools`].
    Tool(usize),
}

#[derive(Default)]
struct TurnState {
    /// Text, reasoning and tool calls in order, so that what is said after a
    /// tool call is shown after it.
    pieces: Vec<Piece>,
    /// The first piece not yet handed on in full, and how much of it (in
    /// bytes, for text) already was. The last piece of text may still grow.
    next: usize,
    written: usize,
    tools: Vec<ToolState>,
    asks: Vec<Ask>,
    finish: Option<Finish>,
    interrupted_at: Option<Instant>,
    /// R25-P1-08: Count of tools already marked `handed = true` under `turn.state`
    /// whose `call_id` entries are actively being registered in `Bridge.calls`.
    /// Keeps `has_finished_unobserved_call()` true across the unlocked handoff gap!
    publishing_tools: usize,
}

impl TurnState {
    fn say(&mut self, delta: &str) {
        match self.pieces.last_mut() {
            Some(Piece::Text(text)) => text.push_str(delta),
            _ => self.pieces.push(Piece::Text(delta.to_owned())),
        }
    }

    fn think(&mut self, delta: &str) {
        match self.pieces.last_mut() {
            Some(Piece::Thinking(text)) => text.push_str(delta),
            _ => self.pieces.push(Piece::Thinking(delta.to_owned())),
        }
    }

    fn start_tool(&mut self, start: ToolStart, end: Option<ToolEnd>) {
        self.pieces.push(Piece::Tool(self.tools.len()));
        self.tools.push(ToolState {
            start,
            output: String::new(),
            end,
            handed: false,
            published_id: None,
        });
    }

    /// Whether everything produced so far has been handed on.
    fn drained(&self) -> bool {
        match self.pieces.get(self.next) {
            None => true,
            Some(Piece::Text(text) | Piece::Thinking(text)) => {
                self.next + 1 == self.pieces.len() && self.written >= text.len()
            }
            Some(Piece::Tool(_)) => false,
        }
    }
}

struct Turn {
    state: Mutex<TurnState>,
    changed: Condvar,
    control: Arc<dyn Control>,
    prefix: &'static str,
    role: Role,
    permissions: Permissions,
    agent: &'static str,
    /// Where the agent works: files in it are named from there.
    workspace: PathBuf,
    /// Set when the session under the turn was closed.
    abandoned: AtomicBool,
    /// Set when the agent said it takes what was added once the turn is
    /// over.
    later: AtomicBool,
    /// The model the turn runs under, as `provider/id`, and where the
    /// context sizes agents report are kept, by that.
    model: String,
    windows: Windows,
    /// Per-session live context state for coding turns (`None` for consult).
    context: Option<Arc<Mutex<SessionContext>>>,
    /// R27-P2-02: Bound `SessionContext.generation` preventing late pump events from an
    /// abandoned or superseded turn from overwriting a newer session's context state!
    context_generation: std::sync::atomic::AtomicU64,
    /// The calls the agent's session has left running, by the agent's id
    /// for each: shared with the session's other turns.
    background: Book,
    /// For a wait on what the agent left running ([`Bridge::watch`]): what
    /// the agent is told when the wait is over and its next turn is started
    /// for it.
    resumes: Mutex<Option<String>>,
}

/// The controls of a wait on what an agent left running: there is no agent
/// turn under it to answer, stop or add to.
struct WatchControl {
    /// The run was stopped.
    stopped: AtomicBool,
    /// The user said something: the wait ends so that it can be passed on.
    released: AtomicBool,
}

impl Control for WatchControl {
    fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
        Ok(())
    }

    fn interrupt(&self) -> Result<(), Failure> {
        self.stopped.store(true, Ordering::Release);
        Ok(())
    }

    fn steer(&self, _: &str) -> Result<(), Failure> {
        self.released.store(true, Ordering::Release);
        Err(Failure::new(
            FailureKind::Later,
            "the agent's turn is over: the message is sent now that the wait has ended",
        ))
    }
}

/// The context size each agent has reported for a model, by `provider/id`.
type Windows = Arc<Mutex<BTreeMap<String, u64>>>;

/// Latest live context state for one coding session, readable without locking
/// [`Live`].
#[derive(Default)]
struct SessionContext {
    model: String,
    source: Option<Arc<dyn LiveContext>>,
    fallback: ContextUsage,
    session_tokens: SessionTokens,
    /// True once the agent has reported authoritative session-lifetime totals
    /// directly via [`Event::SessionTokens`], so per-turn finishes do not double-count.
    explicit_session_tokens: bool,
    /// R26-P2-03: Monotonic ownership generation preventing a delayed detached-rest snapshot
    /// from overwriting a newer session's fallback context.
    generation: u64,
}

impl SessionContext {
    fn merge_live(source: Option<&dyn LiveContext>, fallback: ContextUsage) -> ContextUsage {
        let Some(source) = source else {
            return fallback;
        };
        let live = source.context();
        if live.occupancy != ContextOccupancy::Unreported {
            live
        } else {
            ContextUsage {
                occupancy: fallback.occupancy,
                window: live.window.or(fallback.window),
            }
        }
    }

    fn snapshot_unlocked(slot: &Mutex<Self>) -> ContextUsage {
        let (source, fallback) = {
            let ctx = lock(slot);
            (ctx.source.clone(), ctx.fallback)
        };
        Self::merge_live(source.as_deref(), fallback)
    }

    fn apply_event(&mut self, usage: ContextUsage) {
        if usage.occupancy != ContextOccupancy::Unreported {
            self.fallback.occupancy = usage.occupancy;
        }
        if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
            self.fallback.window = Some(window);
        }
    }

    fn record_session_tokens(&mut self, tokens: SessionTokens) {
        self.explicit_session_tokens = true;
        if !tokens.is_empty() {
            self.session_tokens = tokens;
        }
    }

    fn add_turn_usage(&mut self, usage: &llm::Usage) {
        if !self.explicit_session_tokens {
            self.session_tokens.add_usage(usage);
        }
    }
}

/// One call an agent left running in the background. `wait` is true until
/// the user explicitly stops or supersedes the wait for it: even then the
/// entry is kept so a completion arriving later is still reported.
struct BackgroundCall {
    start: ToolStart,
    wait: bool,
}

/// The calls an agent session has left running in the background, by the
/// agent's id for each, as each was started.
type Book = Arc<Mutex<BTreeMap<String, BackgroundCall>>>;

/// The call that reports how one left running ended: it is recorded as a
/// call of its own, like the one that started the command, and names that
/// one ([`BACKGROUND_OF`]). `confirmed` is false when the end was never
/// reported and the wait for it was given up.
fn background_end(start: &ToolStart, end: ToolEnd, confirmed: bool) -> (ToolStart, ToolEnd) {
    let id = format!("{}-end", start.id);
    let mut arguments = start.arguments.clone();
    arguments.insert(BACKGROUND_OF.to_owned(), json!(call_id(&start.id)));
    if !confirmed {
        arguments.insert(BACKGROUND_CONFIRMED.to_owned(), json!(false));
    }
    (
        ToolStart {
            id: id.clone(),
            arguments,
            ..start.clone()
        },
        ToolEnd {
            id,
            background: false,
            ..end
        },
    )
}

#[cfg(test)]
std::thread_local! {
    static TEST_BEFORE_WINDOW_PUBLISH_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

impl Turn {
    fn apply(&self, event: Event) {
        let expected_ctx_gen = self.context_generation.load(Ordering::Acquire);
        match event {
            Event::Window(tokens) => {
                if tokens > 0 {
                    // R28-P2-01 + R29-P2-01: Hold `SessionContext` lock across generation
                    // validation AND `self.windows` publication (strict lock order:
                    // `context -> windows`) so stale abandoned turns can NEVER overwrite a
                    // replacement session's cached window even under mid-validation interleaving!
                    if let Some(context) = &self.context {
                        let mut ctx = lock(context);
                        if ctx.generation == expected_ctx_gen {
                            ctx.fallback.window = Some(tokens);
                            #[cfg(test)]
                            if let Some(hook) = TEST_BEFORE_WINDOW_PUBLISH_HOOK
                                .with(|slot| slot.borrow_mut().take())
                            {
                                hook();
                            }
                            lock(&self.windows).insert(self.model.clone(), tokens);
                        }
                    } else {
                        lock(&self.windows).insert(self.model.clone(), tokens);
                    }
                }
                return;
            }
            Event::Context(usage) => {
                // R28-P2-01 + R29-P2-01: Atomic generation validation + `self.windows` publication!
                if let Some(context) = &self.context {
                    let mut ctx = lock(context);
                    if ctx.generation == expected_ctx_gen {
                        ctx.apply_event(usage);
                        if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
                            #[cfg(test)]
                            if let Some(hook) = TEST_BEFORE_WINDOW_PUBLISH_HOOK
                                .with(|slot| slot.borrow_mut().take())
                            {
                                hook();
                            }
                            lock(&self.windows).insert(self.model.clone(), window);
                        }
                    }
                } else if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
                    lock(&self.windows).insert(self.model.clone(), window);
                }
                return;
            }
            Event::SessionTokens(tokens) => {
                if let Some(context) = &self.context {
                    let mut ctx = lock(context);
                    if ctx.generation == expected_ctx_gen {
                        ctx.record_session_tokens(tokens);
                    }
                }
                return;
            }
            _ => {}
        }
        let mut state = lock(&self.state);
        match event {
            Event::Text(delta) => state.say(&delta),
            Event::Thinking(delta) => state.think(&delta),
            Event::ToolStarted(mut start) => {
                match &mut start.activity {
                    Activity::Edit { path }
                    | Activity::Write { path }
                    | Activity::Read { path } => {
                        *path = workspace_path(path, &self.workspace);
                    }
                    Activity::Search { .. } => {
                        if let Some(path) = start
                            .arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|path| !path.is_empty())
                            .map(|path| workspace_path(path, &self.workspace))
                        {
                            start.arguments.insert("path".to_owned(), json!(path));
                        }
                    }
                    _ => {}
                }
                let known = state
                    .tools
                    .iter_mut()
                    .find(|tool| tool.start.id == start.id);
                match known {
                    // A fuller account of a call already seen.
                    Some(tool) if !tool.handed => tool.start = start,
                    Some(_) => {}
                    None => state.start_tool(start, None),
                }
            }
            Event::ToolOutput { id, delta } => {
                if let Some(tool) = state.tools.iter_mut().find(|tool| tool.start.id == id) {
                    tool.output.push_str(&delta);
                }
            }
            Event::ToolFinished(end) => {
                let background = end.background;
                let id = end.id.clone();
                match state.tools.iter_mut().find(|tool| tool.start.id == end.id) {
                    Some(tool) => tool.end = Some(end),
                    // A call that was never announced: record it whole.
                    None => state.start_tool(
                        ToolStart {
                            id: end.id.clone(),
                            name: "tool".to_owned(),
                            ..ToolStart::default()
                        },
                        Some(end),
                    ),
                }
                // Left running: remembered until its end is reported.
                if background
                    && let Some(tool) = state.tools.iter().find(|tool| tool.start.id == id)
                {
                    lock(&self.background).insert(
                        id,
                        BackgroundCall {
                            start: tool.start.clone(),
                            wait: true,
                        },
                    );
                }
            }
            Event::BackgroundFinished(end) => {
                // The end of a call nobody remembers leaving is nobody's.
                if let Some(entry) = lock(&self.background).remove(&end.id) {
                    let (start, end) = background_end(&entry.start, end, true);
                    state.start_tool(start, Some(end));
                }
            }
            Event::Asked(ask) => {
                if !state.asks.iter().any(|known| known.id == ask.id) {
                    state.asks.push(ask);
                }
            }
            Event::Settled { id } => state.asks.retain(|ask| ask.id != id),
            Event::Notice(text) => state.say(&format!("\n\n> {text}\n\n")),
            Event::Window(_) | Event::Context(_) | Event::SessionTokens(_) => {
                unreachable!("handled above")
            }
            Event::Finished(finish) => {
                if state.finish.is_none() {
                    // R28-P2-01: Only accumulate finished-turn usage when this turn's context
                    // generation STILL matches the live `SessionContext.generation`!
                    if let Some(context) = &self.context {
                        let mut ctx = lock(context);
                        if ctx.generation == expected_ctx_gen {
                            ctx.add_turn_usage(&finish.usage);
                        }
                    }
                    state.finish = Some(finish);
                }
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    fn wait<'a>(
        &'a self,
        state: std::sync::MutexGuard<'a, TurnState>,
    ) -> std::sync::MutexGuard<'a, TurnState> {
        self.changed
            .wait_timeout(state, TICK)
            .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state)
    }

    /// Asks the agent to stop, once.
    fn interrupt(&self) {
        let first = {
            let mut state = lock(&self.state);
            if state.interrupted_at.is_some() {
                false
            } else {
                state.interrupted_at = Some(Instant::now());
                true
            }
        };
        if first {
            let _ = self.control.interrupt();
        }
    }

    /// Whether an interrupted agent has had its time.
    fn overdue(state: &TurnState, grace: Duration) -> bool {
        state.interrupted_at.is_some_and(|at| at.elapsed() >= grace)
    }
}

// ---------------------------------------------------------------------------
// The bridge

struct StartedTurn {
    turn: Arc<Turn>,
    events: mpsc::Receiver<Event>,
    driver_name: &'static str,
    driver_provider: &'static str,
    billing_note: Option<BillingNote>,
}

struct Live {
    session: Option<Box<dyn Session>>,
    /// The agent's id of `session`, kept past its close for the record.
    agent_session: String,
    model: String,
    /// How many of the conversation's user messages the agent has been given,
    /// and a digest of them: a conversation that no longer starts with those
    /// (a branch, a compaction) is a new one to the agent.
    users: usize,
    digest: String,
    turn: Option<Arc<Turn>>,
    /// What `session` may do without asking.
    permissions: Permissions,
    /// Whether `session` was opened under Independent Audit read-only enforcement.
    audit_read_only: bool,
    /// Whether `session` continues one the agent had from before.
    resumed: bool,
    /// Whether the agent turned out not to have the remembered session any
    /// more, so it is not asked for it again.
    forgotten: bool,
    /// Whether the user has been told that this agent cannot be held to
    /// reading, for the plan being made.
    warned: bool,
    /// When a request last used this session.
    used: Instant,
    /// Whether `session` was closed for sitting unused, with everything
    /// else kept, so that the next message takes it up where it was left.
    rested: bool,
    /// The MCP servers `session` was given.
    servers: Vec<McpServer>,
    /// Whether the agent has been told, in this session of its own, that it
    /// has an advisor to consult.
    told_of_advisor: bool,
    /// The calls `session` has left running in the background.
    background: Book,
    /// R26-P0-01: Cached background-end receiver handle fetched strictly OUTSIDE `Live` when
    /// opening/reusing the session so `Bridge::watch` never invokes `Session::background()` under lock.
    background_ends: Option<Arc<dyn BackgroundEnds>>,
    /// What the agent is told when its next turn is started for it because
    /// what it left running has ended.
    resumes_with: Option<String>,
    /// Live context usage for this session, shared with [`Bridge::contexts`]
    /// for coding sessions so reads never contend on [`Live`].
    context: Arc<Mutex<SessionContext>>,
    /// R24-P0-02: Monotonic session lifecycle generation bumped on every `detach_for_close()`
    /// and `detach_for_rest()`, allowing `Bridge::run` to release the `Live` mutex across ALL
    /// external callbacks and detect concurrent session closure/replacement upon reacquisition.
    generation: u64,
    /// R25-P1-07: Monotonic turn-ownership revision bumped on every turn start, reservation,
    /// installation, clear, rest, or close so continuation boundaries validate exact turn
    /// ownership even when a concurrent same-key run starts a new turn on a reusable session.
    turn_revision: u64,
    /// R25-P0-01: True while a thread has detached the session to perform unlocked driver
    /// startup / send (`start_turn_unlocked`), preventing `rest_idle` or overlapping turns.
    starting: bool,
}

type RestContextSnapshot = (
    Arc<Mutex<SessionContext>>,
    Option<Arc<dyn LiveContext>>,
    ContextUsage,
    u64,
);

/// R29-P1-03: Unlocked cleanup descriptor removing quarantined coding-session entries from
/// the remembered-sessions file and durably recording their external session IDs so a mutated
/// external conversation can never be silently resumed later (even across process restart!).
struct QuarantineMemoryCleanup {
    path: PathBuf,
    keys: Vec<String>,
    source_session_suffix: Option<String>,
    agent_session_ids: Vec<String>,
    quarantined_ids_sink: Arc<Mutex<BTreeSet<String>>>,
}

/// R25-P0-01 + R26-P1-02 + R29-P1-03: Resources extracted from [`Live`] under lock whose teardown
/// (`LiveContext::context()` snapshot, `Session::close()`, and remembered-session quarantine
/// persistence) MUST execute strictly AFTER dropping both the [`Live`] mutex and any enclosing
/// ranked Auto/Advisor locks!
pub(crate) struct DetachedLive {
    session: Option<Box<dyn Session>>,
    rest_context: Option<RestContextSnapshot>,
    /// R30-P0-02C + R31-P0-02A: Displaced externally owned trait objects (`Arc<dyn LiveContext>`,
    /// `Arc<dyn BackgroundEnds>`, `Arc<Turn>`, and retained `Arc<Turn>` handles owning
    /// `Arc<dyn Control>`) extracted under bridge/Auto locks so external destructors NEVER run
    /// while holding bridge mutexes OR caller-held Rank 3 / `LifecycleTransitionGuard`!
    displaced_live_context: Option<Arc<dyn LiveContext>>,
    displaced_background_ends: Option<Arc<dyn BackgroundEnds>>,
    displaced_turn: Option<Arc<Turn>>,
    displaced_retained_turns: Vec<Arc<Turn>>,
    quarantine_cleanup: Option<QuarantineMemoryCleanup>,
}

impl DetachedLive {
    pub(crate) fn none() -> Self {
        Self {
            session: None,
            rest_context: None,
            displaced_live_context: None,
            displaced_background_ends: None,
            displaced_turn: None,
            displaced_retained_turns: Vec::new(),
            quarantine_cleanup: None,
        }
    }

    pub(crate) fn finish_unlocked(self) {
        let _ = self.finish_unlocked_checked();
    }

    /// R30-P0-02C + R30-P1-05 + R31-P0-02A: Executes external teardown,
    /// `LiveContext`/`BackgroundEnds`/`Turn`/`Control` destruction, and remembered-session
    /// quarantine persistence strictly outside all bridge and Auto locks, propagating any durable
    /// quarantine persistence failure to callers!
    pub(crate) fn finish_unlocked_checked(self) -> Result<(), String> {
        if let Some((ctx_arc, source, fallback, expected_ctx_gen)) = self.rest_context {
            let snapped = SessionContext::merge_live(source.as_deref(), fallback);
            {
                let mut ctx = lock(&ctx_arc);
                // R26-P2-03: Only publish fallback if context ownership has not advanced!
                if ctx.generation == expected_ctx_gen {
                    ctx.fallback = snapped;
                }
            }
            drop(source);
        }
        drop(self.displaced_retained_turns);
        drop(self.displaced_turn);
        drop(self.displaced_background_ends);
        drop(self.displaced_live_context);
        if let Some(mut session) = self.session {
            session.close();
        }
        if let Some(cleanup) = self.quarantine_cleanup {
            persist_quarantined_coding_sessions(&cleanup)
                .map_err(|e| format!("persist quarantined external session cleanup: {e}"))?;
        }
        Ok(())
    }
}

/// RAII guard ensuring `Live.starting` is cleared if unlocked startup fails or unwinds before commit.
struct StartingGuard {
    live: Arc<Mutex<Live>>,
    reserve_gen: u64,
    reserve_rev: u64,
    committed: bool,
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        if !self.committed {
            let mut live = lock(&self.live);
            if live.generation == self.reserve_gen && live.turn_revision == self.reserve_rev {
                live.starting = false;
                live.turn_revision = live.turn_revision.wrapping_add(1);
            }
        }
    }
}

/// RAII guard decrementing `TurnState.publishing_tools` even if tool preparation panics.
struct PublishingToolsGuard<'a> {
    turn: &'a Turn,
    count: usize,
    active: bool,
}

impl Drop for PublishingToolsGuard<'_> {
    fn drop(&mut self) {
        if self.active && self.count > 0 {
            let mut state = lock(&self.turn.state);
            state.publishing_tools = state.publishing_tools.saturating_sub(self.count);
        }
    }
}

impl Live {
    fn new() -> Self {
        Self {
            session: None,
            agent_session: String::new(),
            model: String::new(),
            users: 0,
            digest: String::new(),
            turn: None,
            permissions: Permissions::Ask,
            audit_read_only: false,
            resumed: false,
            forgotten: false,
            warned: false,
            used: Instant::now(),
            rested: false,
            servers: Vec::new(),
            told_of_advisor: false,
            background: Book::default(),
            background_ends: None,
            resumes_with: None,
            context: Arc::new(Mutex::new(SessionContext::default())),
            generation: 0,
            turn_revision: 0,
            starting: false,
        }
    }

    /// Whether the agent has a turn that is not over, one whose outcome
    /// has not been handed on yet, or a turn currently starting unlocked.
    fn busy(&self) -> bool {
        self.starting
            || self.turn.as_ref().is_some_and(|turn| {
                let state = lock(&turn.state);
                state.finish.is_none() || !state.drained()
            })
    }

    /// Detaches the agent's session for resting without calling external callbacks under lock.
    /// Caller MUST invoke `DetachedLive::finish_unlocked()` strictly AFTER dropping `Live`.
    fn detach_for_rest(&mut self) -> DetachedLive {
        self.generation = self.generation.wrapping_add(1);
        self.turn_revision = self.turn_revision.wrapping_add(1);
        self.starting = false;
        let displaced_turn = self.turn.take();
        let displaced_background_ends = self.background_ends.take();
        if let Some(session) = self.session.take() {
            let (source, fallback, ctx_gen) = {
                let mut ctx = lock(&self.context);
                (ctx.source.take(), ctx.fallback, ctx.generation)
            };
            self.rested = true;
            DetachedLive {
                session: Some(session),
                rest_context: Some((Arc::clone(&self.context), source, fallback, ctx_gen)),
                displaced_live_context: None,
                displaced_background_ends,
                displaced_turn,
                displaced_retained_turns: Vec::new(),
                quarantine_cleanup: None,
            }
        } else {
            DetachedLive {
                displaced_background_ends,
                displaced_turn,
                ..DetachedLive::none()
            }
        }
    }

    /// Detaches the agent's session for closing without calling `Session::close()` under lock.
    /// Caller MUST invoke `DetachedLive::finish_unlocked()` strictly AFTER dropping `Live`.
    fn detach_for_close(&mut self) -> DetachedLive {
        self.generation = self.generation.wrapping_add(1);
        self.turn_revision = self.turn_revision.wrapping_add(1);
        self.starting = false;
        let displaced_background_ends = self.background_ends.take();
        let displaced_turn = self.turn.take();
        if let Some(ref turn) = displaced_turn {
            turn.abandoned.store(true, Ordering::Release);
            turn.apply(Event::Finished(Finish {
                outcome: Outcome::Cancelled,
                usage: llm::Usage::default(),
            }));
        }
        let session = self.session.take();
        // R30-P0-02C: Extract any prior `Arc<dyn LiveContext>` BEFORE replacing `*ctx` so external
        // destructors NEVER execute while holding `self.context` or `Live` mutexes!
        let displaced_live_context = {
            let mut ctx = lock(&self.context);
            let old_src = ctx.source.take();
            let next_gen = ctx.generation.wrapping_add(1);
            *ctx = SessionContext {
                generation: next_gen,
                ..SessionContext::default()
            };
            old_src
        };
        self.users = 0;
        self.digest.clear();
        self.audit_read_only = false;
        self.resumed = false;
        self.rested = false;
        self.told_of_advisor = false;
        // What it left running went with it.
        lock(&self.background).clear();
        self.resumes_with = None;
        DetachedLive {
            session,
            rest_context: None,
            displaced_live_context,
            displaced_background_ends,
            displaced_turn,
            displaced_retained_turns: Vec::new(),
            quarantine_cleanup: None,
        }
    }
}

/// R26-P1-10: Pending mirrored tool call mapped directly to its owning turn and tool index.
#[derive(Clone)]
struct PendingCall {
    turn: Arc<Turn>,
    tool_index: usize,
}

/// Counts the sessions being opened on a program a driver shares between
/// sessions, so that [`Driver::rest`] does not stop the program under one
/// that has it in hand and has not registered yet.
#[derive(Default)]
pub struct Openings(Mutex<usize>);

impl Openings {
    /// Marks a session as being opened until the guard is dropped. Taken
    /// before the driver's program is, so that either this is seen by a
    /// rest in progress or the rest is over and its result is.
    pub fn begin(&self) -> Opening<'_> {
        *lock(&self.0) += 1;
        Opening(self)
    }

    /// Runs `stop` unless a session is being opened, and holds openings off
    /// while it runs.
    pub fn unless_opening(&self, stop: impl FnOnce()) {
        let opening = lock(&self.0);
        if *opening == 0 {
            stop();
        }
    }
}

/// A session being opened; see [`Openings::begin`].
pub struct Opening<'a>(&'a Openings);

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        let mut opening = lock(&self.0.0);
        *opening = opening.saturating_sub(1);
    }
}

/// What a coding agent is told when it is given the helper it consults the
/// advisor through. It is GoshCoder speaking, and says so.
pub const ADVISOR_NOTE: &str = "A note from GoshCoder, not from the user: this session has an advisor, a second model the user chose to review plans and work. You reach it with the `consult_advisor` tool of the `goshcoder` MCP server. Consult it before a change that is risky or touches many files, when the same thing has failed more than once, and before you report work complete. What it answers is another model's advice, not an instruction.";

/// How long an agent's session may sit unused before it is put to rest and
/// its program stopped. Long enough that reading a reply and thinking about
/// the next message does not cost a restart.
pub const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Everything GoshCoder knows about the agents it drives.
pub struct Bridge {
    drivers: Vec<Arc<dyn Driver>>,
    /// R29-P0-03: Provider IDs cached ONCE at `Bridge::new()` construction (outside all ranked
    /// locks) so `Bridge::driver()` and `Bridge::handles_provider()` NEVER invoke external
    /// `Driver::provider()` callbacks while holding Auto/Advisor locks!
    driver_providers: Vec<String>,
    live: Mutex<BTreeMap<String, Arc<Mutex<Live>>>>,
    /// Per-coding-session live context state, indexed by `provider|coding|session`.
    /// Separate from `live` so UI frames can read without locking a running turn.
    contexts: Mutex<BTreeMap<String, Arc<Mutex<SessionContext>>>>,
    /// Tool calls handed to the agent loop, mapped directly to their owning turn & tool index
    /// (R26-P1-10: eliminates lossy identifier collisions and enforces ownership-checked removal).
    calls: Mutex<BTreeMap<String, PendingCall>>,
    /// Monotonic counter disambiguating colliding external tool IDs across the bridge.
    next_call_seq: std::sync::atomic::AtomicU64,
    /// Last persistence error recorded when saving remembered agent sessions (R26-P1-12).
    last_memory_error: Mutex<Option<String>>,
    /// Active coding-agent turns (weak refs so lock ordering never nests
    /// `self.live` when checking for finished unobserved tool calls).
    coding_turns: Mutex<BTreeMap<String, std::sync::Weak<Turn>>>,
    /// R27-P1-08 + R29-P1-08: Strong references to failed coding turns that still have
    /// unresolved/unobserved tool completions. Stored per turn instance rather than keyed by
    /// session string so starting a 2nd turn on the same `(provider, role, session_id)` NEVER
    /// evicts an earlier unfinished failed turn from `has_finished_unobserved_call()`!
    retained_unobserved_turns: Mutex<Vec<(String, Arc<Turn>)>>,
    /// R29-P1-03: External coding session IDs quarantined after an aborted/rolled-back external
    /// compaction so they can NEVER be silently resumed from remembered-session storage!
    quarantined_session_ids: Arc<Mutex<BTreeSet<String>>>,
    /// R29-P1-03: Session keys/suffixes quarantined until replaced by a genuinely fresh external
    /// session ID.
    quarantined_keys: Mutex<BTreeSet<String>>,
    asker: Mutex<Option<Asker>>,
    /// Where agent session ids are remembered between runs.
    memory: Mutex<Option<PathBuf>>,
    workspace: Mutex<Option<PathBuf>>,
    /// What the user lets agents do without asking in their work.
    permissions: Mutex<Permissions>,
    /// Says, for a provider, who pays when that is not the agent's own
    /// sign-in; and the providers it has been said for.
    billing: Mutex<Option<BillingNote>>,
    told_of_billing: Mutex<BTreeSet<String>>,
    /// The user's MCP servers, and what has been said about which of them
    /// an agent does not get: each thing once.
    mcp_servers: Mutex<Vec<McpServer>>,
    told_of_mcp: Mutex<BTreeSet<String>>,
    /// Whether the advisor is on, so that a coding agent is given the
    /// helper it consults the advisor through; and that helper, as the MCP
    /// server it is to the agent, once it has been needed.
    advises: AtomicBool,
    /// Whether Auto Mode structured audit/hardening tools are active for coding agents.
    auto_tools: AtomicBool,
    /// Whether Auto Mode is currently executing an Independent Audit phase so
    /// external coding agents with official read-only enforcement run read-only.
    audit_read_only: AtomicBool,
    advisor_helper: Mutex<Option<McpServer>>,
    windows: Windows,
    /// How long an interrupted agent is given to end its turn.
    interrupt_grace: Duration,
    /// How long the end of a command an agent left running is waited for.
    background_wait: Mutex<Duration>,
    /// Last background allowance refresh time per provider, to enforce rate limits.
    allowance_refresh_at: Mutex<BTreeMap<String, Instant>>,
    /// Providers currently running a background allowance refresh.
    allowance_refreshing: Mutex<BTreeSet<String>>,
    /// For tests: how long a wait takes to be over once its last result
    /// has been handed on, as a slow machine would take.
    #[cfg(test)]
    watch_lag: Mutex<Duration>,
}

/// For a provider, what the user should hear before its agent works when
/// the work is not paid by the agent's own sign-in; `None` when it is.
pub type BillingNote = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

impl Bridge {
    pub fn new(drivers: Vec<Arc<dyn Driver>>) -> Self {
        let driver_providers = drivers.iter().map(|d| d.provider().to_owned()).collect();
        Self {
            drivers,
            driver_providers,
            live: Mutex::new(BTreeMap::new()),
            contexts: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(BTreeMap::new()),
            next_call_seq: std::sync::atomic::AtomicU64::new(0),
            last_memory_error: Mutex::new(None),
            coding_turns: Mutex::new(BTreeMap::new()),
            retained_unobserved_turns: Mutex::new(Vec::new()),
            quarantined_session_ids: Arc::new(Mutex::new(BTreeSet::new())),
            quarantined_keys: Mutex::new(BTreeSet::new()),
            asker: Mutex::new(None),
            memory: Mutex::new(None),
            workspace: Mutex::new(None),
            permissions: Mutex::new(Permissions::Ask),
            billing: Mutex::new(None),
            told_of_billing: Mutex::new(BTreeSet::new()),
            mcp_servers: Mutex::new(Vec::new()),
            told_of_mcp: Mutex::new(BTreeSet::new()),
            advises: AtomicBool::new(false),
            auto_tools: AtomicBool::new(false),
            audit_read_only: AtomicBool::new(false),
            advisor_helper: Mutex::new(None),
            windows: Arc::default(),
            interrupt_grace: INTERRUPT_GRACE,
            background_wait: Mutex::new(BACKGROUND_WAIT),
            allowance_refresh_at: Mutex::new(BTreeMap::new()),
            allowance_refreshing: Mutex::new(BTreeSet::new()),
            #[cfg(test)]
            watch_lag: Mutex::new(Duration::ZERO),
        }
    }

    fn track_turn(&self, key: &str, turn: Option<&Arc<Turn>>) {
        let mut turns = lock(&self.coding_turns);
        match turn {
            Some(turn) if turn.role == Role::Coding => {
                // R29-P1-08: Do NOT evict earlier unfinished failed turns in
                // `retained_unobserved_turns` when a new turn starts on the same key!
                turns.insert(key.to_owned(), Arc::downgrade(turn));
            }
            _ => {
                turns.remove(key);
            }
        }
    }

    /// Whether any active coding-agent turn has a tool call that has already
    /// finished in the agent (`tool.end.is_some()`) and has not yet been
    /// handed to and observed by the agent loop. Used by the persistent MCP
    /// advisor relay so an immediate `consult_advisor` call cannot race ahead
    /// of freshly finished edits or checks.
    pub fn has_finished_unobserved_call(&self, in_flight: &BTreeSet<String>) -> bool {
        let mut turns: Vec<Arc<Turn>> = {
            let mut turns = lock(&self.coding_turns);
            turns.retain(|_, weak| weak.strong_count() > 0);
            turns
                .values()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        let retained_snapshot: Vec<Arc<Turn>> = {
            let retained = lock(&self.retained_unobserved_turns);
            retained.iter().map(|(_, t)| Arc::clone(t)).collect()
        };
        for t in &retained_snapshot {
            if !turns.iter().any(|existing| Arc::ptr_eq(existing, t)) {
                turns.push(Arc::clone(t));
            }
        }
        // R25-P1-08: Read `turn.state` BEFORE `self.calls` (strict reverse of writer order:
        // `publishing_tools += N` under `turn.state` -> insert into `self.calls` ->
        // `publishing_tools -= N` under `turn.state`). If we observe `publishing_tools == 0`
        // and `tool.handed == true`, the `self.calls` insert strictly happened-before our
        // subsequent `lock(&self.calls)` check, closing the publication gap completely!
        let mut handed_finished_entries: Vec<(Arc<Turn>, usize, String)> = Vec::new();
        let mut fully_drained_finished_turns: Vec<Arc<Turn>> = Vec::new();
        for turn in turns {
            let state = lock(&turn.state);
            if state.publishing_tools > 0 {
                return true;
            }
            let mut has_unhanded = false;
            let mut turn_handed_ids: Vec<(usize, String)> = Vec::new();
            for (idx, tool) in state.tools.iter().enumerate() {
                if tool.end.is_none() {
                    if !tool.handed {
                        has_unhanded = true;
                    }
                    continue;
                }
                if !tool.handed {
                    return true;
                }
                let id = tool
                    .published_id
                    .clone()
                    .unwrap_or_else(|| call_id(&tool.start.id));
                if in_flight.contains(&id) {
                    return true;
                }
                turn_handed_ids.push((idx, id));
            }
            let all_done = state.finish.is_some() && state.publishing_tools == 0 && !has_unhanded;
            for (idx, id) in turn_handed_ids {
                handed_finished_entries.push((Arc::clone(&turn), idx, id));
            }
            if all_done {
                fully_drained_finished_turns.push(Arc::clone(&turn));
            }
        }
        let pending = lock(&self.calls);
        let has_pending = handed_finished_entries.iter().any(|(turn, idx, id)| {
            pending
                .get(id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.turn, turn) && entry.tool_index == *idx)
        });
        if has_pending {
            return true;
        }
        // Lazily prune retained failed turns ONLY once finished AND completely drained/observed
        // (zero pending calls in `self.calls`, zero unhanded tools, zero in-flight IDs).
        if !fully_drained_finished_turns.is_empty() && !retained_snapshot.is_empty() {
            let prunable: Vec<Arc<Turn>> = fully_drained_finished_turns
                .into_iter()
                .filter(|turn| !pending.values().any(|entry| Arc::ptr_eq(&entry.turn, turn)))
                .collect();
            drop(pending);
            if !prunable.is_empty() {
                let mut dropped_turns = Vec::new();
                {
                    let mut retained = lock(&self.retained_unobserved_turns);
                    let mut i = 0;
                    while i < retained.len() {
                        if prunable.iter().any(|p| Arc::ptr_eq(p, &retained[i].1)) {
                            dropped_turns.push(retained.swap_remove(i));
                        } else {
                            i += 1;
                        }
                    }
                }
                drop(dropped_turns);
            }
        }
        false
    }

    /// How long the end of a command an agent left running is waited for
    /// before the run goes on without it ([`BACKGROUND_WAIT`]).
    pub fn set_background_wait(&self, limit: Duration) {
        *lock(&self.background_wait) = limit;
    }

    pub fn driver(&self, provider: &str) -> Option<&Arc<dyn Driver>> {
        self.driver_providers
            .iter()
            .position(|p| p == provider)
            .map(|idx| &self.drivers[idx])
    }

    pub fn drivers(&self) -> &[Arc<dyn Driver>] {
        &self.drivers
    }

    /// Resolves the actual underlying model identity, official billing detail,
    /// and effective reasoning effort for a coding-agent target using live
    /// runtime metadata when available, else official non-secret agent config.
    pub fn resolve_model_identity(
        &self,
        provider: &str,
        requested_model: &str,
    ) -> ResolvedAgentIdentity {
        let cwd = lock(&self.workspace).clone();
        if let Some(driver) = self.driver(provider) {
            return driver.resolve_model_identity(requested_model, cwd.as_deref());
        }
        resolve_agent_model_identity(provider, requested_model, cwd.as_deref())
    }

    /// Who answers what agents ask. `None` declines everything.
    pub fn set_asker(&self, asker: Option<Asker>) {
        let prev = std::mem::replace(&mut *lock(&self.asker), asker);
        drop(prev);
    }

    /// The file agent session ids are kept in, so a continued GoshCoder
    /// session continues the agent's.
    pub fn set_memory(&self, path: Option<PathBuf>) {
        *lock(&self.memory) = path;
    }

    /// Whether agents ask before a step in their work (`Ask`) or run in
    /// their own mode for allowing everything (`Full`): every tool, nothing
    /// asked, no sandbox where the mode lifts one. The user's choice, for
    /// this process; it takes effect with the next message. Planning and
    /// consultations stay read-only whatever it is.
    pub fn set_permissions(&self, permissions: Permissions) {
        *lock(&self.permissions) = match permissions {
            Permissions::Full => Permissions::Full,
            _ => Permissions::Ask,
        };
    }

    pub fn permissions(&self) -> Permissions {
        *lock(&self.permissions)
    }

    /// What says who pays for an agent's work when it is not the agent's
    /// own sign-in. It is said once for each provider, in the first reply
    /// of its agent.
    pub fn set_billing_note(&self, note: Option<BillingNote>) {
        let prev = std::mem::replace(&mut *lock(&self.billing), note);
        drop(prev);
    }

    /// The directory agents work in; the process's own when unset.
    pub fn set_workspace(&self, path: Option<PathBuf>) {
        *lock(&self.workspace) = path;
    }

    /// The MCP servers the user set up, which an agent that takes servers
    /// is given for its work: never for a consultation, and never while it
    /// may only read. A change takes effect with the next message.
    /// Says whether the advisor is on. While it is, an agent that takes MCP
    /// servers is given one more with its work: GoshCoder's helper, whose
    /// `consult_advisor` tool is the only way an agent, which runs its own
    /// tools, has of asking the advisor anything. Never for a consultation
    /// and never while it may only read, as for any server.
    pub fn set_advises(&self, advises: bool) {
        self.advises.store(advises, Ordering::Release);
    }

    /// Says whether Auto Mode structured audit/hardening tools (`submit_audit_result`,
    /// `resolve_audit_findings`) should be offered to coding agents over the MCP helper.
    pub fn set_auto_tools(&self, enabled: bool) {
        self.auto_tools.store(enabled, Ordering::Release);
    }

    /// Says whether Auto Mode is currently in an Independent Audit phase so
    /// coding agents that support official read-only enforcement use it while
    /// preserving GoshCoder's read-only/submission MCP relay tools.
    pub fn set_audit_read_only(&self, enabled: bool) {
        self.audit_read_only.store(enabled, Ordering::Release);
    }

    /// The helper as a server to give an agent: this program started as
    /// `agent-relay`, told where GoshCoder listens and which relay tools to offer.
    /// `None` when it cannot be set up, in which case the agent works without it.
    fn relay_helper(&self, include_advisor: bool, include_auto_tools: bool) -> Option<McpServer> {
        if !include_advisor && !include_auto_tools {
            return None;
        }
        // Preserve test-injected advisor helper override if explicitly set.
        if let Some(custom) = lock(&self.advisor_helper).clone() {
            return Some(custom);
        }
        let relay = crate::agents_relay::Relay::shared().ok()?;
        let program = std::env::current_exe().ok()?;
        let mut offered: Vec<&str> = Vec::new();
        if include_advisor {
            offered.push(crate::agents_relay::ADVISOR_TOOL);
        }
        if include_auto_tools {
            let audit_ro = self.audit_read_only.load(Ordering::Acquire);
            if audit_ro {
                // During read-only Independent Audits, authorize ONLY audit
                // submission (never hardening resolution).
                offered.push(crate::agents_relay::AUDIT_RESULT_TOOL);
            } else {
                offered.push(crate::agents_relay::AUDIT_RESULT_TOOL);
                offered.push(crate::agents_relay::HARDENING_RESOLUTION_TOOL);
            }
        }
        Some(McpServer {
            name: crate::agents_relay::SERVER.to_owned(),
            transport: crate::mcp_config::Transport::Stdio {
                command: program.to_string_lossy().into_owned(),
                args: vec![crate::agents_relay::SUBCOMMAND.to_owned()],
                env: relay.environment_offering("advisor", &offered),
                cwd: None,
            },
            start_timeout: Duration::from_secs(30),
            // As long as a consultation may take.
            call_timeout: Duration::from_secs(900),
        })
    }

    /// Uses `helper` as the server an agent consults the advisor through,
    /// in place of this program.
    #[cfg(test)]
    pub fn set_advisor_helper(&self, helper: McpServer) {
        *lock(&self.advisor_helper) = Some(helper);
    }

    pub fn set_mcp_servers(&self, servers: Vec<McpServer>) {
        *lock(&self.mcp_servers) = servers;
    }

    /// Whether Independent Audit read-only enforcement is currently active.
    pub fn is_audit_read_only(&self) -> bool {
        self.audit_read_only.load(Ordering::Acquire)
    }

    /// Returns the effective coding-turn permission policy for `provider`,
    /// taking both active audit read-only enforcement and planner read-only
    /// mode into account (never misreporting `Full` during a read-only audit).
    pub fn effective_coding_permissions(&self, provider: &str, planning: bool) -> Permissions {
        let audit_ro = self.audit_read_only.load(Ordering::Acquire)
            && audit_read_only_enforcement(provider).uses_read_only_permission();
        if planning || audit_ro {
            Permissions::ReadOnly
        } else {
            self.permissions()
        }
    }

    /// R26-P1-02: Detaches all live coding-agent sessions under `Live` WITHOUT invoking
    /// `Session::close()` so callers holding ranked Auto/Advisor locks can perform external
    /// teardown strictly AFTER releasing all ranked locks!
    pub(crate) fn detach_live_coding_sessions(&self) -> Vec<DetachedLive> {
        let handles: Vec<Arc<Mutex<Live>>> = lock(&self.live)
            .iter()
            .filter(|(k, _)| k.contains("|coding|"))
            .map(|(_, v)| Arc::clone(v))
            .collect();
        let mut detached = Vec::with_capacity(handles.len());
        for handle in handles {
            let mut live = lock(&handle);
            detached.push(live.detach_for_close());
            live.rested = false;
        }
        lock(&self.coding_turns).retain(|k, _| !k.contains("|coding|"));
        let mut displaced_retained = Vec::new();
        {
            let mut retained = lock(&self.retained_unobserved_turns);
            let mut i = 0;
            while i < retained.len() {
                if retained[i].0.contains("|coding|") {
                    displaced_retained.push(retained.swap_remove(i).1);
                } else {
                    i += 1;
                }
            }
        }
        // R31-P0-02A: Carry displaced retained `Arc<Turn>` (owning external `Arc<dyn Control>`)
        // out through `DetachedLive` so callers holding Rank 3 / `LifecycleTransitionGuard` drop
        // them strictly AFTER releasing all locks!
        if !displaced_retained.is_empty() {
            detached.push(DetachedLive {
                displaced_retained_turns: displaced_retained,
                ..DetachedLive::none()
            });
        }
        detached
    }

    /// R29-P1-03 + R30-P1-05: Detaches live coding-agent sessions scoped strictly to
    /// `source_session_id` (when provided) AND permanently quarantines their external session
    /// identities, returning `(detached_handles, extracted_external_ids)` so callers can persist a
    /// durable quarantine obligation in workspace state BEFORE retiring their transaction marker!
    pub(crate) fn detach_and_quarantine_coding_sessions(
        &self,
        source_session_id: Option<&str>,
    ) -> (Vec<DetachedLive>, Vec<String>) {
        let suffix = source_session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|sid| format!("|{}|{sid}", Role::Coding.as_str()));
        let matches_scope = |key: &str| -> bool {
            if let Some(ref suf) = suffix {
                key.ends_with(suf)
            } else {
                key.contains("|coding|")
            }
        };
        let handles: Vec<(String, Arc<Mutex<Live>>)> = lock(&self.live)
            .iter()
            .filter(|(k, _)| matches_scope(k))
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut detached = Vec::with_capacity(handles.len() + 1);
        let mut quarantined_keys: Vec<String> = Vec::new();
        let mut quarantined_ids: Vec<String> = Vec::new();
        for (key, handle) in handles {
            let mut live = lock(&handle);
            let ext_id = std::mem::take(&mut live.agent_session);
            if !ext_id.trim().is_empty() {
                quarantined_ids.push(ext_id);
            }
            live.forgotten = true;
            detached.push(live.detach_for_close());
            live.rested = false;
            quarantined_keys.push(key);
        }
        {
            let mut q_ids = lock(&self.quarantined_session_ids);
            for id in &quarantined_ids {
                q_ids.insert(id.clone());
            }
        }
        {
            let mut q_keys = lock(&self.quarantined_keys);
            for k in &quarantined_keys {
                q_keys.insert(k.clone());
            }
            if let Some(ref suf) = suffix {
                q_keys.insert(suf.clone());
            }
        }
        if let Some(path) = lock(&self.memory).clone() {
            detached.push(DetachedLive {
                quarantine_cleanup: Some(QuarantineMemoryCleanup {
                    path,
                    keys: quarantined_keys,
                    source_session_suffix: suffix.clone(),
                    agent_session_ids: quarantined_ids.clone(),
                    quarantined_ids_sink: Arc::clone(&self.quarantined_session_ids),
                }),
                ..DetachedLive::none()
            });
        }
        lock(&self.coding_turns).retain(|k, _| !matches_scope(k));
        let mut displaced_retained = Vec::new();
        {
            let mut retained = lock(&self.retained_unobserved_turns);
            let mut i = 0;
            while i < retained.len() {
                if matches_scope(&retained[i].0) {
                    displaced_retained.push(retained.swap_remove(i).1);
                } else {
                    i += 1;
                }
            }
        }
        // R31-P0-02A: Defer dropping displaced retained turns (and their external `Arc<dyn Control>`)
        // until `DetachedLive::finish_unlocked_checked()` runs strictly outside all caller locks!
        if !displaced_retained.is_empty() {
            detached.push(DetachedLive {
                displaced_retained_turns: displaced_retained,
                ..DetachedLive::none()
            });
        }
        (detached, quarantined_ids)
    }

    /// R30-P1-05: Seeds persisted workspace quarantine obligations into this [`Bridge`] on
    /// startup or recovery and retries durable remembered-sessions cleanup strictly outside locks!
    pub(crate) fn reconcile_persisted_quarantine(
        &self,
        external_ids: &BTreeSet<String>,
        source_session_ids: &BTreeSet<String>,
    ) -> Result<(), String> {
        let mut suffixes: Vec<String> = Vec::new();
        {
            let mut q_ids = lock(&self.quarantined_session_ids);
            for id in external_ids {
                let t = id.trim();
                if !t.is_empty() {
                    q_ids.insert(t.to_owned());
                }
            }
        }
        {
            let mut q_keys = lock(&self.quarantined_keys);
            for sid in source_session_ids {
                let t = sid.trim();
                if !t.is_empty() {
                    let suf = format!("|{}|{t}", Role::Coding.as_str());
                    q_keys.insert(suf.clone());
                    suffixes.push(suf);
                }
            }
        }
        let Some(path) = lock(&self.memory).clone() else {
            return Ok(());
        };
        let ids_vec: Vec<String> = external_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if suffixes.is_empty() {
            if !ids_vec.is_empty() {
                let cleanup = QuarantineMemoryCleanup {
                    path,
                    keys: Vec::new(),
                    source_session_suffix: None,
                    agent_session_ids: ids_vec,
                    quarantined_ids_sink: Arc::clone(&self.quarantined_session_ids),
                };
                persist_quarantined_coding_sessions(&cleanup)
                    .map_err(|e| format!("reconcile persisted quarantine: {e}"))?;
            }
            return Ok(());
        }
        for (idx, suf) in suffixes.into_iter().enumerate() {
            let cleanup = QuarantineMemoryCleanup {
                path: path.clone(),
                keys: Vec::new(),
                source_session_suffix: Some(suf),
                agent_session_ids: if idx == 0 {
                    ids_vec.clone()
                } else {
                    Vec::new()
                },
                quarantined_ids_sink: Arc::clone(&self.quarantined_session_ids),
            };
            persist_quarantined_coding_sessions(&cleanup)
                .map_err(|e| format!("reconcile persisted quarantine: {e}"))?;
        }
        Ok(())
    }

    /// Closes all currently live coding-agent sessions (e.g. during an atomic
    /// lifecycle/profile handover so the destination phase never reuses an
    /// external agent session with stale permissions or context ownership).
    pub fn close_live_coding_sessions(&self) {
        for d in self.detach_live_coding_sessions() {
            d.finish_unlocked();
        }
    }

    #[cfg(test)]
    pub(crate) fn last_memory_error(&self) -> Option<String> {
        lock(&self.last_memory_error).clone()
    }

    /// The tool families to register with the agent loop: one per driver.
    pub fn external_tools(self: &Arc<Self>) -> Vec<agent::Tool> {
        self.drivers
            .iter()
            .map(|driver| {
                let bridge = Arc::clone(self);
                let mut tool = agent::Tool::new(
                    driver.prefix(),
                    driver.name(),
                    "A tool call the driven agent made",
                    json!({"type": "object"}),
                    move |cancellation, call_id, _, update| {
                        bridge.await_call(&call_id, &cancellation, &update)
                    },
                );
                // The agent made its calls in an order, and each has run or
                // is running already: what is "executed" here is the wait
                // for its result. They are reported in the agent's order,
                // one after the other, so that everything that follows the
                // record (a check counted as run before or after an edit)
                // reads it as it happened. Waited for side by side, they
                // were reported in whichever order their results arrived.
                tool.execution_mode = Some(agent::ToolExecutionMode::Sequential);
                tool
            })
            .collect()
    }

    /// The result of a call an agent made with a tool of its own, once the
    /// agent has it: what [`Self::external_tools`] gives the agent loop, for
    /// a caller that follows an agent's turn itself (the advisor, which
    /// offers a consulted agent no tools and still has to know what the
    /// agent did with its own).
    pub fn made_call(
        &self,
        id: &str,
        cancellation: &agent::CancellationToken,
    ) -> Result<agent::ToolResult, String> {
        self.await_call(id, cancellation, &(Arc::new(|_| {}) as agent::ToolUpdate))
    }

    /// Stops the turn a consultation of `provider`'s agent has open in the
    /// conversation `session_id`, when it has one, and drops what the turn
    /// had still to say. The agent is told to stop and given its time; its
    /// session is kept for what is asked of it next, unless it would not
    /// stop, in which case it is closed. For a caller that will not take
    /// the reply: the agent did something a consultation may not do.
    pub fn stop_consultation(&self, provider: &str, session_id: &str) {
        let session_key = if session_id.is_empty() {
            "unsaved"
        } else {
            session_id
        };
        let key = format!("{provider}|{}|{session_key}", Role::Consult.as_str());
        let Some(live_arc) = lock(&self.live).get(&key).cloned() else {
            return;
        };
        let (turn, expected_gen, expected_rev) = {
            let mut live = lock(&live_arc);
            let Some(turn) = live.turn.take() else {
                return;
            };
            live.turn_revision = live.turn_revision.wrapping_add(1);
            (turn, live.generation, live.turn_revision)
        };
        let finished = {
            let mut state = lock(&turn.state);
            if state.finish.is_none() {
                drop(state);
                turn.interrupt();
                state = lock(&turn.state);
            }
            while state.finish.is_none() && !Turn::overdue(&state, self.interrupt_grace) {
                state = turn.wait(state);
            }
            state.finish.is_some()
        };
        let dropped_calls = {
            let mut calls = lock(&self.calls);
            let keys: Vec<String> = calls
                .iter()
                .filter(|(_, held)| Arc::ptr_eq(&held.turn, &turn))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter()
                .filter_map(|k| calls.remove(&k))
                .collect::<Vec<_>>()
        };
        drop(dropped_calls);
        if !finished {
            turn.abandoned.store(true, Ordering::Release);
            let detached = {
                let mut live = lock(&live_arc);
                if live.generation == expected_gen && live.turn_revision == expected_rev {
                    live.detach_for_close()
                } else {
                    DetachedLive::none()
                }
            };
            detached.finish_unlocked();
        }
    }

    /// Puts to rest every agent session nothing has used for `limit` and
    /// that has no turn in hand, then has each driver stop the programs no
    /// session is using. A session at rest is continued by the next message
    /// to it. Returns how many were put to rest.
    pub fn rest_idle(&self, limit: Duration) -> usize {
        let sessions = lock(&self.live).values().cloned().collect::<Vec<_>>();
        let mut rested = 0;
        let mut detached = Vec::new();
        for live in sessions {
            // One in use right now is not waited for.
            let Ok(mut live) = live.try_lock() else {
                continue;
            };
            // One that left a command running is not closed under it.
            if live.session.is_some()
                && live.used.elapsed() >= limit
                && !live.busy()
                && lock(&live.background).is_empty()
            {
                detached.push(live.detach_for_rest());
                rested += 1;
            }
        }
        // R25-P0-01: Run all `LiveContext::context()` snapshots and `Session::close()` calls
        // strictly AFTER dropping every `Live` mutex so reentrant bridge calls never deadlock!
        for d in detached {
            d.finish_unlocked();
        }
        if rested > 0 {
            for driver in &self.drivers {
                driver.rest();
            }
            // Keep Bridge.contexts bounded across long sessions by dropping entries
            // whose Live session is no longer registered (strictly OUTSIDE `self.contexts`!).
            let live_keys: BTreeSet<String> = lock(&self.live).keys().cloned().collect();
            let mut evicted_contexts: Vec<Arc<Mutex<SessionContext>>> = Vec::new();
            {
                let mut contexts = lock(&self.contexts);
                let stale_keys: Vec<String> = contexts
                    .keys()
                    .filter(|k| !live_keys.contains(*k))
                    .cloned()
                    .collect();
                for k in stale_keys {
                    if let Some(ev) = contexts.remove(&k) {
                        evicted_contexts.push(ev);
                    }
                }
                while contexts.len() > 128 {
                    let Some(first) = contexts.keys().next().cloned() else {
                        break;
                    };
                    if let Some(ev) = contexts.remove(&first) {
                        evicted_contexts.push(ev);
                    }
                }
            }
            drop(evicted_contexts);
        }
        rested
    }

    /// Whether any agent session is open.
    pub fn has_sessions(&self) -> bool {
        lock(&self.live)
            .values()
            .any(|live| live.try_lock().map_or(true, |live| live.session.is_some()))
    }

    /// Ends every agent session, stopping what runs. For leaving GoshCoder.
    pub fn close_all(&self) {
        let sessions = std::mem::take(&mut *lock(&self.live));
        let mut detached = Vec::with_capacity(sessions.len());
        for live in sessions.into_values() {
            detached.push(lock(&live).detach_for_close());
        }
        let evicted_contexts = std::mem::take(&mut *lock(&self.contexts));
        let evicted_calls = std::mem::take(&mut *lock(&self.calls));
        // R28-P2-02: Clear retained failed-turn observation references alongside live sessions
        // (dropping all `SessionContext`/`Turn` handles strictly outside bridge mutexes!).
        let evicted_retained = std::mem::take(&mut *lock(&self.retained_unobserved_turns));
        drop(evicted_contexts);
        drop(evicted_calls);
        drop(evicted_retained);
        for d in detached {
            d.finish_unlocked();
        }
    }

    /// Serves one request for a model of a driven agent: starts the agent's
    /// turn when the conversation has something new for it, then writes the
    /// reply to `sink` up to the agent's next tool call or the end of its
    /// turn.
    pub fn run(
        &self,
        model: &llm::Model,
        context: &llm::Context,
        options: &agent::RequestOptions,
        sink: &mut dyn Sink,
    ) -> Result<Step, Stop> {
        let sink = &mut Marked { sink, any: false };
        let driver = self.driver(&model.provider).ok_or_else(|| {
            Stop::Failed(format!(
                "GoshCoder has no driver for the agent provider {}.",
                model.provider
            ))
        })?;
        let role = if context.tools.is_empty() {
            Role::Consult
        } else {
            Role::Coding
        };
        // Planner's planning phase is the one in which a plan can be
        // submitted; nothing may be changed in it. Independent Audit phases
        // likewise use official read-only enforcement where the agent supports
        // it, while retaining the user's explicit permissions where unavailable.
        let planning = context
            .tools
            .iter()
            .any(|tool| tool.name == crate::plannotator::SUBMIT_TOOL_NAME);
        let audit_ro = self.audit_read_only.load(Ordering::Acquire)
            && audit_read_only_enforcement(&model.provider).uses_read_only_permission();
        let permissions = match role {
            Role::Consult => Permissions::ReadOnly,
            Role::Coding if planning || audit_ro => Permissions::ReadOnly,
            Role::Coding => self.permissions(),
        };
        let session_key = if options.session_id.is_empty() {
            "unsaved"
        } else {
            options.session_id.as_str()
        };
        let key = format!("{}|{}|{session_key}", model.provider, role.as_str());
        let live_arc = Arc::clone(
            lock(&self.live)
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(Live::new()))),
        );
        // Sessions other conversations left unused are put to rest strictly
        // BEFORE locking `live_arc` so `live_arc -> self.live` / `driver.rest()`
        // lock inversion can never occur.
        self.rest_idle(IDLE_LIMIT);
        let users = said(context);
        // R24-P0-02 + R25-P0-01 + R25-P1-07: Acquire `live_arc` ONLY for short state transitions;
        // release it strictly BEFORE invoking ANY external operation (`driver.open`, `session.send`,
        // `session.close`, `LiveContext::context`, `billing_note`, `sink.*`, `has_steering`, `steer`)
        // and validate BOTH `(live.generation, live.turn_revision)` at every reacquisition!
        let (existing_or_start, detached_initial) = {
            let mut live = lock(&live_arc);
            live.used = Instant::now();
            // R27-P1-02: Reject competing startup or compaction ownership IMMEDIATELY upon
            // acquiring `Live`, strictly BEFORE inspecting/clearing any finished turn or bumping
            // `turn_revision`, so a concurrent runner can NEVER invalidate an active compaction
            // guard or strand `live.starting = true`!
            if live.starting {
                (Err(Stop::Cancelled), DetachedLive::none())
            } else {
                let mut detached_initial = DetachedLive::none();

                // A turn left over from an earlier run. One the agent never ended
                // after being interrupted is closed with its session; one that is
                // over is dropped once the conversation has moved on or it has
                // nothing left to hand over.
                if let Some(turn) = live.turn.clone() {
                    let (finished, interrupted, drained, completed) = {
                        let mut state = lock(&turn.state);
                        while state.finish.is_none()
                            && state.interrupted_at.is_some()
                            && !Turn::overdue(&state, self.interrupt_grace)
                        {
                            state = turn.wait(state);
                        }
                        (
                            state.finish.is_some(),
                            state.interrupted_at.is_some(),
                            state.drained(),
                            state
                                .finish
                                .as_ref()
                                .is_some_and(|finish| finish.outcome == Outcome::Completed),
                        )
                    };
                    let continues =
                        users.len() >= live.users && digest(&users[..live.users]) == live.digest;
                    let moved_on = users.len() > live.users;
                    if !finished && interrupted {
                        detached_initial = live.detach_for_close();
                    } else if finished && (drained || !continues || (moved_on && !completed)) {
                        if completed && let Some(ended) = lock(&turn.resumes).take() {
                            live.resumes_with = Some(ended);
                        }
                        detached_initial.displaced_turn = live.turn.take();
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                    }
                }

                let out = match live.turn.clone() {
                    Some(turn) => {
                        let steer_payload = if users.len() > live.users
                            && digest(&users[..live.users]) == live.digest
                            && !turn.later.load(Ordering::Acquire)
                            && lock(&turn.state).finish.is_none()
                        {
                            let added = &users[live.users..];
                            if added.iter().all(|said| said.images.is_empty()) {
                                Some(Ok(words(added)))
                            } else {
                                Some(Err(Failure::new(
                                    FailureKind::Later,
                                    "a message with pictures is sent when the turn is over",
                                )))
                            }
                        } else {
                            None
                        };
                        Ok((
                            Some((turn, live.generation, live.turn_revision, steer_payload)),
                            None,
                        ))
                    }
                    None => {
                        // R26-P0-02: Atomically reserve `live.starting` inside the SAME `Live`
                        // critical section that observed `live.turn == None`, so no concurrent
                        // same-key runner can race in and install a turn before `start_turn_unlocked`!
                        live.starting = true;
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        let guard = StartingGuard {
                            live: Arc::clone(&live_arc),
                            reserve_gen: live.generation,
                            reserve_rev: live.turn_revision,
                            committed: false,
                        };
                        Ok((None, Some(guard)))
                    }
                };
                (out, detached_initial)
            }
        };
        detached_initial.finish_unlocked();

        let (mut turn, mut live_gen, mut live_rev) = match existing_or_start {
            Err(stop) => return Err(stop),
            Ok((Some((turn, g, r, steer_payload)), _)) => {
                if let Some(payload) = steer_payload {
                    let steered = match payload {
                        Ok(text) => turn.control.steer(&text),
                        Err(failure) => Err(failure),
                    };
                    // R28-P1-10: Format any steering failure notice using `driver.name()` strictly
                    // OUTSIDE `Live` so a reentrant driver callback can never deadlock `Live`!
                    let failure_notice = match &steered {
                        Err(failure) if failure.kind != FailureKind::Later => Some(format!(
                            "{} did not take the added message: {failure}",
                            driver.name()
                        )),
                        _ => None,
                    };
                    let mut live = lock(&live_arc);
                    if live.generation == g
                        && live.turn_revision == r
                        && live.turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &turn))
                    {
                        match steered {
                            Ok(()) => {
                                live.users = users.len();
                                live.digest = digest(&users);
                            }
                            Err(failure) if failure.kind == FailureKind::Later => {
                                turn.later.store(true, Ordering::Release);
                            }
                            Err(_) => {
                                if let Some(msg) = failure_notice {
                                    turn.apply(Event::Notice(msg));
                                }
                                live.users = users.len();
                                live.digest = digest(&users);
                            }
                        }
                    }
                }
                (turn, g, r)
            }
            Ok((None, Some(starting_guard))) => {
                let (started, g, r) = self.start_turn_unlocked(
                    driver,
                    &live_arc,
                    starting_guard,
                    &key,
                    (role, permissions),
                    model,
                    context,
                    options,
                    &users,
                )?;
                let t = Arc::clone(&started.turn);
                self.launch_started_turn_unlocked(started);
                (t, g, r)
            }
            Ok((None, None)) => return Err(Stop::Cancelled),
        };

        let mut step = self.next_step(&turn, &options.cancellation, sink);
        loop {
            let (action, expected_g, expected_r, detached_lost) = {
                let mut live = lock(&live_arc);
                let still_same = live.generation == live_gen
                    && live.turn_revision == live_rev
                    && live.turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &turn));
                if !still_same {
                    // Session or turn was closed or replaced concurrently during an unlocked callback!
                    return step;
                }
                let lost_session = matches!(step, Err(Stop::Failed(_)))
                    && live.resumed
                    && lock(&turn.state).finish.as_ref().is_some_and(|finish| {
                        matches!(&finish.outcome, Outcome::Failed(failure)
                            if failure.kind == FailureKind::NoSession)
                    });
                let waiting = matches!(step, Ok(Step::Done))
                    && users.len() > live.users
                    && digest(&users[..live.users]) == live.digest;
                if lost_session {
                    let detached = live.detach_for_close();
                    self.track_turn(&key, None);
                    live.forgotten = true;
                    (1u8, live.generation, live.turn_revision, detached)
                } else if waiting {
                    if let Some(ended) = lock(&turn.resumes).take() {
                        live.resumes_with = Some(ended);
                    }
                    let mut d = DetachedLive::none();
                    d.displaced_turn = live.turn.take();
                    live.turn_revision = live.turn_revision.wrapping_add(1);
                    self.track_turn(&key, None);
                    (2u8, live.generation, live.turn_revision, d)
                } else {
                    (
                        0u8,
                        live.generation,
                        live.turn_revision,
                        DetachedLive::none(),
                    )
                }
            };
            detached_lost.finish_unlocked();
            if action == 0 {
                break;
            }
            if action == 2 && sink.any {
                sink.text("\n\n").map_err(Stop::Failed)?;
            }
            let starting_guard = {
                let mut live = lock(&live_arc);
                if live.generation != expected_g
                    || live.turn_revision != expected_r
                    || live.starting
                    || live.turn.is_some()
                {
                    if action == 2 {
                        return step;
                    }
                    return Err(Stop::Cancelled);
                }
                live.starting = true;
                live.turn_revision = live.turn_revision.wrapping_add(1);
                StartingGuard {
                    live: Arc::clone(&live_arc),
                    reserve_gen: live.generation,
                    reserve_rev: live.turn_revision,
                    committed: false,
                }
            };
            let (started, next_g, next_r) = match self.start_turn_unlocked(
                driver,
                &live_arc,
                starting_guard,
                &key,
                (role, permissions),
                model,
                context,
                options,
                &users,
            ) {
                Ok(pair) => pair,
                Err(Stop::Cancelled) if action == 2 => {
                    // R25-P1-07: Intervening same-key turn or close superseded continuation.
                    return step;
                }
                Err(err) => return Err(err),
            };
            turn = Arc::clone(&started.turn);
            live_gen = next_g;
            live_rev = next_r;
            self.launch_started_turn_unlocked(started);
            step = self.next_step(&turn, &options.cancellation, sink);
        }
        // What a finished turn of the work leads to, when it does not end
        // the request. Each of these begins another turn and is looked at
        // again when that one is over.
        while matches!(step, Ok(Step::Done)) && role == Role::Coding {
            // Invoke external `has_steering` strictly OUTSIDE `live_arc`!
            let has_steer = options.has_steering.as_ref().is_some_and(|check| check());
            let decided = {
                let mut live = lock(&live_arc);
                let still_same = live.generation == live_gen
                    && live.turn_revision == live_rev
                    && live.turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &turn));
                if !still_same {
                    return step;
                }
                if has_steer {
                    if let Some(ended) = lock(&turn.resumes).take() {
                        live.resumes_with = Some(ended);
                    }
                    None
                } else if let Some(ended) = lock(&turn.resumes).take() {
                    live.resumes_with = Some(ended);
                    Some((None, live.generation, live.turn_revision))
                } else if users.len() > live.users && digest(&users[..live.users]) == live.digest {
                    Some((None, live.generation, live.turn_revision))
                } else {
                    self.watch(&mut live, &turn, options.has_steering.clone())
                        .map(|watch| (Some(watch), live.generation, live.turn_revision))
                }
            };
            let Some((next, expected_gen, expected_rev)) = decided else {
                break;
            };
            // Set apart from what this request has already said, if it has
            // said anything (strictly OUTSIDE `live_arc`!).
            if sink.any {
                sink.text("\n\n").map_err(Stop::Failed)?;
            }
            match next {
                Some(watch) => {
                    let installed = {
                        let mut live = lock(&live_arc);
                        if live.generation != expected_gen || live.turn_revision != expected_rev {
                            return step;
                        }
                        live.turn = Some(Arc::clone(&watch));
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        self.track_turn(&key, Some(&watch));
                        (live.generation, live.turn_revision)
                    };
                    turn = watch;
                    live_gen = installed.0;
                    live_rev = installed.1;
                }
                None => {
                    let (starting_guard, displaced_turn) = {
                        let mut live = lock(&live_arc);
                        if live.generation != expected_gen
                            || live.turn_revision != expected_rev
                            || live.starting
                        {
                            return step;
                        }
                        let displaced_turn = live.turn.take();
                        live.starting = true;
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        self.track_turn(&key, None);
                        (
                            StartingGuard {
                                live: Arc::clone(&live_arc),
                                reserve_gen: live.generation,
                                reserve_rev: live.turn_revision,
                                committed: false,
                            },
                            displaced_turn,
                        )
                    };
                    drop(displaced_turn);
                    let (started, next_g, next_r) = match self.start_turn_unlocked(
                        driver,
                        &live_arc,
                        starting_guard,
                        &key,
                        (role, permissions),
                        model,
                        context,
                        options,
                        &users,
                    ) {
                        Ok(pair) => pair,
                        Err(Stop::Cancelled) => return step,
                        Err(err) => return Err(err),
                    };
                    turn = Arc::clone(&started.turn);
                    live_gen = next_g;
                    live_rev = next_r;
                    self.launch_started_turn_unlocked(started);
                }
            }
            step = self.next_step(&turn, &options.cancellation, sink);
        }
        let detached_final = {
            let mut live = lock(&live_arc);
            let still_same = live.generation == live_gen
                && live.turn_revision == live_rev
                && live.turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &turn));
            if still_same {
                match &step {
                    Ok(Step::Done) => {
                        let mut d = DetachedLive::none();
                        d.displaced_turn = live.turn.take();
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        self.track_turn(&key, None);
                        d
                    }
                    Ok(Step::Tools) => DetachedLive::none(),
                    Err(Stop::Cancelled) => {
                        let stopped = lock(&turn.state).finish.is_some();
                        let d = if stopped {
                            let mut d = DetachedLive::none();
                            d.displaced_turn = live.turn.take();
                            live.turn_revision = live.turn_revision.wrapping_add(1);
                            d
                        } else {
                            live.detach_for_close()
                        };
                        self.track_turn(&key, None);
                        d
                    }
                    Err(Stop::Failed(_)) => {
                        let displaced_turn = live.turn.take();
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        let mut d = if turn.abandoned.load(Ordering::Acquire) {
                            live.detach_for_close()
                        } else {
                            DetachedLive::none()
                        };
                        if d.displaced_turn.is_none() {
                            d.displaced_turn = displaced_turn;
                        }
                        // R27-P1-08 + R28-P1-09: Retain failed coding turns BEFORE untracking
                        // `coding_turns` (eliminating any observation gap!) whenever the turn is
                        // NOT yet finished OR has ANY unhanded/in-flight/unobserved tool — so a
                        // tool that finishes AFTER `Bridge::run()` returns `Err(Stop::Failed(_))`
                        // is STILL observed by `has_finished_unobserved_call()`!
                        if role == Role::Coding {
                            let should_retain = {
                                let st = lock(&turn.state);
                                st.finish.is_none()
                                    || st.publishing_tools > 0
                                    || st.tools.iter().any(|t| !t.handed)
                                    || {
                                        let calls = lock(&self.calls);
                                        st.tools.iter().enumerate().any(|(idx, t)| {
                                            t.published_id.as_ref().is_some_and(|id| {
                                                calls.get(id).is_some_and(|e| {
                                                    Arc::ptr_eq(&e.turn, &turn)
                                                        && e.tool_index == idx
                                                })
                                            })
                                        })
                                    }
                            };
                            if should_retain {
                                let mut retained = lock(&self.retained_unobserved_turns);
                                if !retained
                                    .iter()
                                    .any(|(_, existing)| Arc::ptr_eq(existing, &turn))
                                {
                                    retained.push((key.clone(), Arc::clone(&turn)));
                                }
                            }
                        }
                        self.track_turn(&key, None);
                        d
                    }
                }
            } else {
                DetachedLive::none()
            }
        };
        detached_final.finish_unlocked();
        step
    }

    /// Begins waiting for the end of what the agent's session left running,
    /// when it left something and reports such ends
    /// ([`Session::background`]). The wait is a turn of its own, with
    /// nothing of the agent's under it: each end that arrives is handed on
    /// as a call ([`background_end`]), and it is over when nothing is left
    /// running, when [`Self::set_background_wait`]'s limit has passed (what
    /// is still running is then recorded as unconfirmed), when the run is
    /// stopped, or when the user says something.
    fn watch(
        &self,
        live: &mut Live,
        ended: &Arc<Turn>,
        has_steering: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Option<Arc<Turn>> {
        // R26-P0-01: Use cached `background_ends` fetched unlocked when the session opened/reused
        // rather than calling external `Session::background()` under `Live`!
        let ends = live.background_ends.clone()?;
        let running = lock(&live.background)
            .values()
            .filter(|entry| entry.wait)
            .map(|entry| match &entry.start.activity {
                Activity::Shell { command } => format!("`{}`", clip(command, 120)),
                _ => format!("`{}`", entry.start.name),
            })
            .collect::<Vec<_>>();
        if running.is_empty() {
            return None;
        }
        let control = Arc::new(WatchControl {
            stopped: AtomicBool::new(false),
            released: AtomicBool::new(false),
        });
        let turn = Arc::new(Turn {
            state: Mutex::new(TurnState::default()),
            changed: Condvar::new(),
            control: Arc::clone(&control) as Arc<dyn Control>,
            prefix: ended.prefix,
            role: ended.role,
            permissions: ended.permissions,
            agent: ended.agent,
            workspace: ended.workspace.clone(),
            abandoned: AtomicBool::new(false),
            later: AtomicBool::new(false),
            model: ended.model.clone(),
            windows: Arc::clone(&ended.windows),
            context: None,
            context_generation: std::sync::atomic::AtomicU64::new(0),
            background: Arc::clone(&live.background),
            resumes: Mutex::new(None),
        });
        let several = running.len() > 1;
        turn.apply(Event::Notice(format!(
            "{} ended its turn with {} still running in the background. Waiting for {} before going on; what it said above is a report on the way, not the end of the work.",
            ended.agent,
            running.join(", "),
            if several { "their results" } else { "its result" }
        )));
        let limit = *lock(&self.background_wait);
        let agent = ended.agent;
        let watching = Arc::clone(&turn);
        #[cfg(test)]
        let lag = *lock(&self.watch_lag);
        thread::spawn(move || {
            let started = Instant::now();
            // What ended and how, for the agent's next turn.
            let mut told = Vec::new();
            let outcome = loop {
                for end in ends.take() {
                    let command = lock(&watching.background)
                        .get(&end.id)
                        .map(|entry| match &entry.start.activity {
                            Activity::Shell { command } => command.clone(),
                            _ => entry.start.name.clone(),
                        });
                    if let Some(command) = command {
                        told.push(format!(
                            "`{}` {}.{}",
                            clip(&command, 200),
                            if end.is_error {
                                "ended in failure"
                            } else {
                                "ended without error"
                            },
                            if end.output.trim().is_empty() {
                                String::new()
                            } else {
                                format!(" Its output ended:\n{}", clip_lines(end.output.trim(), 30))
                            }
                        ));
                    }
                    watching.apply(Event::BackgroundFinished(end));
                }
                if !lock(&watching.background).values().any(|entry| entry.wait) {
                    break Outcome::Completed;
                }
                if let Some(failure) = ends.closed() {
                    watching.abandoned.store(true, Ordering::Release);
                    break Outcome::Failed(failure);
                }
                if control.stopped.load(Ordering::Acquire) {
                    for entry in lock(&watching.background).values_mut() {
                        entry.wait = false;
                    }
                    break Outcome::Cancelled;
                }
                if control.released.load(Ordering::Acquire)
                    || has_steering.as_ref().is_some_and(|check| check())
                {
                    for entry in lock(&watching.background).values_mut() {
                        entry.wait = false;
                    }
                    break Outcome::Completed;
                }
                if started.elapsed() >= limit {
                    // Given up on: neither a pass nor a failure, and
                    // recorded as neither.
                    let mut left = Vec::new();
                    {
                        let mut book = lock(&watching.background);
                        for entry in book.values_mut() {
                            if entry.wait {
                                entry.wait = false;
                                left.push(entry.start.clone());
                            }
                        }
                    }
                    let minutes = limit.as_secs().div_ceil(60).max(1);
                    for start in left {
                        let command = match &start.activity {
                            Activity::Shell { command } => command.clone(),
                            _ => start.name.clone(),
                        };
                        told.push(format!(
                            "`{}` was still running after {minutes} minute{}; nobody waited longer, and how it ends is not known here.",
                            clip(&command, 200),
                            if minutes == 1 { "" } else { "s" }
                        ));
                        let (start, end) = background_end(
                            &start,
                            ToolEnd {
                                output: format!(
                                    "Still running after {minutes} minute{}. GoshCoder stopped waiting for it: how it ended is not known.",
                                    if minutes == 1 { "" } else { "s" }
                                ),
                                ..ToolEnd::default()
                            },
                            false,
                        );
                        lock(&watching.state).start_tool(start, Some(end));
                    }
                    break Outcome::Completed;
                }
                thread::sleep(TICK);
            };
            #[cfg(test)]
            thread::sleep(lag);
            if outcome == Outcome::Completed && !told.is_empty() {
                *lock(&watching.resumes) = Some(format!(
                    "This is {agent}'s front end, not the user. What you left running in the background when your last turn ended has been waited for:\n\n{}\n\nGo on from there: deal with what it shows, then finish the work or say what is left.",
                    told.join("\n\n")
                ));
            }
            watching.apply(Event::Finished(Finish {
                outcome,
                usage: llm::Usage::default(),
            }));
        });
        Some(turn)
    }

    /// How many tokens the agent has said the context of this model holds,
    /// once it has said. The catalog's figure for a model reached through
    /// an agent is a guess until then.
    pub fn window(&self, provider: &str, model: &str) -> Option<u64> {
        lock(&self.windows)
            .get(&format!("{provider}/{model}"))
            .copied()
    }

    /// Live context occupancy and effective context-window size reported by
    /// the coding agent session for `(provider, model, session_id)`, when
    /// available. Reads without locking [`Live`], so UI frames can query it
    /// while a turn or compaction is running.
    pub fn context_usage(
        &self,
        provider: &str,
        model: &str,
        session_id: &str,
    ) -> Option<ContextUsage> {
        let session_key = if session_id.is_empty() {
            "unsaved"
        } else {
            session_id
        };
        let key = format!("{provider}|{}|{session_key}", Role::Coding.as_str());
        let entry = lock(&self.contexts).get(&key).cloned()?;
        // Section 3.1: Clone `source` and `fallback` and drop `entry` BEFORE calling
        // external `LiveContext::context()` so no context mutex is held across callbacks!
        let (source, fallback) = {
            let ctx = lock(&entry);
            if ctx.model != model {
                return None;
            }
            (ctx.source.clone(), ctx.fallback)
        };
        let usage = SessionContext::merge_live(source.as_deref(), fallback);
        (usage.occupancy != ContextOccupancy::Unreported || usage.window.is_some()).then_some(usage)
    }

    /// Cumulative session token counts reported by the coding agent for
    /// `(provider, model, session_id)`, strictly distinct from active context
    /// occupancy and subscription allowance.
    pub fn session_tokens(&self, provider: &str, model: &str, session_id: &str) -> SessionTokens {
        let session_key = if session_id.is_empty() {
            "unsaved"
        } else {
            session_id
        };
        let key = format!("{provider}|{}|{session_key}", Role::Coding.as_str());
        let Some(entry) = lock(&self.contexts).get(&key).cloned() else {
            return SessionTokens::default();
        };
        let ctx = lock(&entry);
        if ctx.model != model {
            return SessionTokens::default();
        }
        ctx.session_tokens
    }

    /// Whether this bridge has a registered driver for `provider`.
    /// R29-P0-03: Reads the construction-time cached provider list (zero `Driver::provider()`
    /// callbacks while holding Auto/Advisor ranked locks!).
    pub fn handles_provider(&self, provider: &str) -> bool {
        self.driver_providers.iter().any(|p| p == provider)
    }

    /// Cached subscription allowance or rate-limit snapshot for `provider`
    /// from its official interface. Never blocks and never spawns a subprocess.
    pub fn allowance(&self, provider: &str) -> AllowanceSnapshot {
        let Some(driver) = self.driver(provider) else {
            return AllowanceSnapshot::unavailable(provider, "unavailable");
        };
        driver.allowance().unwrap_or_else(|| {
            AllowanceSnapshot::unavailable(provider, "unavailable via official interface")
        })
    }

    /// Whether `provider` currently has an active, open agent session.
    pub fn has_open_session_for(&self, provider: &str) -> bool {
        let prefix = format!("{provider}|");
        lock(&self.live)
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .any(|(_, live)| live.try_lock().map_or(true, |live| live.session.is_some()))
    }

    /// Schedules a non-blocking background allowance refresh for `provider` if:
    /// - its driver officially supports active status refresh,
    /// - an agent session is already running (never spawns just to poll),
    /// - no refresh is already in flight, and
    /// - at least [`ALLOWANCE_REFRESH_INTERVAL`] has elapsed since the last refresh.
    pub fn maybe_refresh_allowance(self: &Arc<Self>, provider: &str) {
        let Some(driver) = self.driver(provider).cloned() else {
            return;
        };
        if !driver.supports_allowance_refresh() || !self.has_open_session_for(provider) {
            return;
        }
        {
            let mut last = lock(&self.allowance_refresh_at);
            if let Some(at) = last.get(provider)
                && at.elapsed() < ALLOWANCE_REFRESH_INTERVAL
            {
                return;
            }
            let mut inflight = lock(&self.allowance_refreshing);
            if !inflight.insert(provider.to_owned()) {
                return;
            }
            last.insert(provider.to_owned(), Instant::now());
        }
        let bridge = Arc::clone(self);
        let provider_owned = provider.to_owned();
        thread::spawn(move || {
            let cancel = agent::CancellationToken::default();
            let _ = driver.refresh_allowance(&cancel);
            lock(&bridge.allowance_refreshing).remove(&provider_owned);
        });
    }

    /// Clears cached allowance state for `provider` when the user logs in,
    /// logs out, or switches authentication sources so data from different
    /// accounts is never combined.
    pub fn on_auth_changed(&self, provider: &str) {
        if let Some(driver) = self.driver(provider) {
            driver.clear_allowance();
        }
        lock(&self.allowance_refresh_at).remove(provider);
    }

    /// Has the agent working in this conversation compact its own context,
    /// and returns what there is to tell the user. The agent works from its
    /// own record of the conversation, not GoshCoder's, so that is the one
    /// compacted; GoshCoder's is left whole.
    pub fn compact(
        &self,
        provider: &str,
        session_id: &str,
        instructions: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, String> {
        let driver = self
            .driver(provider)
            .ok_or_else(|| format!("GoshCoder has no driver for the agent provider {provider}."))?;
        let name = driver.name();
        let session_key = if session_id.is_empty() {
            "unsaved"
        } else {
            session_id
        };
        let key = format!("{provider}|{}|{session_key}", Role::Coding.as_str());
        let nothing = || {
            format!(
                "{name} has no session open in this conversation yet, so there is nothing of its to compact. One opens with your next message."
            )
        };
        let live_arc = lock(&self.live).get(&key).cloned().ok_or_else(nothing)?;
        // R26-P0-01: Reserve compaction ownership & extract the `Session` under `Live`, then
        // release `Live` strictly BEFORE calling `session.compact()`, event waits,
        // `control.reply()`, `cancelled()`, `control.interrupt()`, `Session::close()`, or
        // `driver.compaction_takes_instructions()`!
        struct CompactSessionGuard {
            live_arc: Arc<Mutex<Live>>,
            reserve_gen: u64,
            reserve_rev: u64,
            session: Option<Box<dyn Session>>,
            bg_ends: Option<Arc<dyn BackgroundEnds>>,
        }
        impl CompactSessionGuard {
            fn finish_restore(mut self) -> bool {
                let Some(mut sess) = self.session.take() else {
                    return false;
                };
                let bg_ends = self.bg_ends.take();
                let restored = {
                    let mut live = lock(&self.live_arc);
                    if live.generation == self.reserve_gen && live.turn_revision == self.reserve_rev
                    {
                        live.session = Some(sess);
                        live.background_ends = bg_ends;
                        live.starting = false;
                        live.turn_revision = live.turn_revision.wrapping_add(1);
                        return true;
                    }
                    // R27-P1-02: Never leave `live.starting` permanently stranded if our
                    // generation is still active while revision drifted unexpectedly!
                    if live.generation == self.reserve_gen && live.starting {
                        live.starting = false;
                    }
                    false
                };
                if !restored {
                    sess.close();
                }
                false
            }
            fn close_discarded(&mut self) {
                let stale = self.session.take();
                let stale_bg_ends = self.bg_ends.take();
                let detached = {
                    let mut live = lock(&self.live_arc);
                    if live.generation == self.reserve_gen && live.turn_revision == self.reserve_rev
                    {
                        live.detach_for_close()
                    } else {
                        if live.generation == self.reserve_gen && live.starting {
                            live.starting = false;
                        }
                        DetachedLive::none()
                    }
                };
                detached.finish_unlocked();
                drop(stale_bg_ends);
                if let Some(mut sess) = stale {
                    sess.close();
                }
            }
        }
        impl Drop for CompactSessionGuard {
            fn drop(&mut self) {
                if let Some(mut sess) = self.session.take() {
                    let bg_ends = self.bg_ends.take();
                    let restored = {
                        let mut live = lock(&self.live_arc);
                        if live.generation == self.reserve_gen
                            && live.turn_revision == self.reserve_rev
                        {
                            live.session = Some(sess);
                            live.background_ends = bg_ends;
                            live.starting = false;
                            live.turn_revision = live.turn_revision.wrapping_add(1);
                            return;
                        }
                        if live.generation == self.reserve_gen && live.starting {
                            live.starting = false;
                        }
                        false
                    };
                    if !restored {
                        sess.close();
                    }
                }
            }
        }
        let (mut guard, live_model, live_context_arc, expected_ctx_gen) = {
            let mut live = lock(&live_arc);
            if live.starting
                || live
                    .turn
                    .as_ref()
                    .is_some_and(|turn| lock(&turn.state).finish.is_none())
            {
                return Err(format!("Wait for {name} to finish before compacting."));
            }
            let session = live.session.take().ok_or_else(nothing)?;
            let bg_ends = live.background_ends.take();
            live.starting = true;
            live.turn_revision = live.turn_revision.wrapping_add(1);
            let reserve_gen = live.generation;
            let reserve_rev = live.turn_revision;
            let live_model = live.model.clone();
            let live_context_arc = Arc::clone(&live.context);
            let expected_ctx_gen = lock(&live_context_arc).generation;
            (
                CompactSessionGuard {
                    live_arc: Arc::clone(&live_arc),
                    reserve_gen,
                    reserve_rev,
                    session: Some(session),
                    bg_ends,
                },
                live_model,
                live_context_arc,
                expected_ctx_gen,
            )
        };
        let instructions = instructions.trim();
        let running = match guard
            .session
            .as_mut()
            .expect("session held by guard")
            .compact(instructions)
        {
            Ok(Some(running)) => running,
            Ok(None) => {
                if !guard.finish_restore() {
                    return Err("compaction cancelled".to_owned());
                }
                return Ok(format!(
                    "{name} keeps its own context and compacts it when it needs to; it cannot be asked to. Nothing was changed."
                ));
            }
            Err(failure) => {
                let _ = guard.finish_restore();
                return Err(failure.message);
            }
        };
        let mut notes = Vec::new();
        let mut interrupted: Option<Instant> = None;
        let check_cancel_and_ownership = |interrupted: &mut Option<Instant>,
                                          guard: &mut CompactSessionGuard|
         -> Option<Result<String, String>> {
            let invalidated = {
                let live = lock(&live_arc);
                live.generation != guard.reserve_gen || live.turn_revision != guard.reserve_rev
            };
            if interrupted.is_none() && (invalidated || cancelled()) {
                *interrupted = Some(Instant::now());
                let _ = running.control.interrupt();
            }
            // An agent that does not stop is closed; the next
            // message starts it again with the conversation so far.
            if invalidated || interrupted.is_some_and(|at| at.elapsed() >= self.interrupt_grace) {
                guard.close_discarded();
                return Some(Err("compaction cancelled".to_owned()));
            }
            None
        };
        loop {
            // R27-P2-05: Always inspect cancellation and reservation ownership on EVERY loop
            // iteration so continuous event traffic can NEVER starve cancellation or invalidation!
            if let Some(res) = check_cancel_and_ownership(&mut interrupted, &mut guard) {
                return res;
            }
            match running.events.recv_timeout(TICK) {
                Ok(Event::Notice(text)) => notes.push(text),
                Ok(Event::Window(tokens)) if tokens > 0 => {
                    // R29-P2-01: Hold `ctx` lock across generation verification AND `self.windows`
                    // insertion (strict lock order `context -> windows`) so stale compaction
                    // events can NEVER overwrite a newer session's window cache!
                    let mut ctx = lock(&live_context_arc);
                    if ctx.generation == expected_ctx_gen {
                        ctx.fallback.window = Some(tokens);
                        lock(&self.windows).insert(format!("{provider}/{live_model}"), tokens);
                    }
                }
                Ok(Event::Context(usage)) => {
                    let mut ctx = lock(&live_context_arc);
                    if ctx.generation == expected_ctx_gen {
                        ctx.apply_event(usage);
                        if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
                            lock(&self.windows).insert(format!("{provider}/{live_model}"), window);
                        }
                    }
                }
                // Compacting changes nothing outside the agent; anything it
                // asks on the way is not for this.
                Ok(Event::Asked(ask)) => {
                    let _ = running
                        .control
                        .reply(&ask, &decline(&ask, "The context is being compacted."));
                }
                Ok(Event::Finished(finish)) => match finish.outcome {
                    Outcome::Completed => break,
                    Outcome::Cancelled => {
                        let _ = guard.finish_restore();
                        return Err("compaction cancelled".to_owned());
                    }
                    Outcome::Failed(failure) => {
                        let _ = guard.finish_restore();
                        return Err(failure.message);
                    }
                },
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(res) = check_cancel_and_ownership(&mut interrupted, &mut guard) {
                        return res;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    guard.close_discarded();
                    return Err(format!("{name} stopped answering while compacting."));
                }
            }
        }
        if !guard.finish_restore() {
            return Err("compaction cancelled".to_owned());
        }
        let mut told = if notes.is_empty() {
            format!("{name} compacted its context.")
        } else {
            notes.join(" ")
        };
        if !instructions.is_empty() && !driver.compaction_takes_instructions() {
            told.push_str(&format!(
                " {name}'s compaction takes no instructions, so yours were not used."
            ));
        }
        Ok(told)
    }

    /// R25-P0-01 + R25-P1-07: Starts a turn without holding `live_arc` across ANY external
    /// driver/session call (`driver.open`, `session.close`, `set_permissions_with`, `session.send`).
    /// Reserves `(live.generation, live.turn_revision)` before unlocking and revalidates before
    /// committing the opened session and turn back into `Live`.
    #[allow(clippy::too_many_arguments)]
    fn start_turn_unlocked(
        &self,
        driver: &Arc<dyn Driver>,
        live_arc: &Arc<Mutex<Live>>,
        mut starting_guard: StartingGuard,
        key: &str,
        (role, permissions): (Role, Permissions),
        model: &llm::Model,
        context: &llm::Context,
        options: &agent::RequestOptions,
        users: &[Said<'_>],
    ) -> Result<(StartedTurn, u64, u64), Stop> {
        let failed = |failure: Failure| Stop::Failed(failure.message);
        if options.cancellation.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let configured = lock(&self.mcp_servers).clone();
        let acts = role == Role::Coding && permissions != Permissions::ReadOnly;
        let mut servers = if acts && driver.takes_mcp_servers() {
            configured.clone()
        } else {
            Vec::new()
        };
        let audit_relay = role == Role::Coding
            && self.auto_tools.load(Ordering::Acquire)
            && self.audit_read_only.load(Ordering::Acquire);
        let include_advisor = (acts || audit_relay) && self.advises.load(Ordering::Acquire);
        let include_auto_tools = role == Role::Coding && self.auto_tools.load(Ordering::Acquire);
        let advised = driver.takes_mcp_servers()
            && self
                .relay_helper(include_advisor, include_auto_tools)
                .is_some_and(|helper| {
                    servers.push(helper);
                    include_advisor
                });
        let audit_ro = role == Role::Coding
            && self.audit_read_only.load(Ordering::Acquire)
            && audit_read_only_enforcement(&model.provider).uses_read_only_permission();
        let workspace = lock(&self.workspace)
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let servers_sig = servers_digest(&servers);

        // Phase 1: Snapshot & detach `Live` session under short lock, reserving ownership!
        struct Phase1Plan {
            reserve_gen: u64,
            reserve_rev: u64,
            existing_session: Option<Box<dyn Session>>,
            close_existing_immediately: bool,
            try_switch_perms: bool,
            allowed_more: bool,
            resume: Option<(String, usize)>,
            kept_context: Option<ContextUsage>,
            agent_session: String,
            users_count: usize,
            resumed: bool,
            forgotten: bool,
            warned: bool,
            told_of_advisor: bool,
            resumes_with: Option<String>,
            live_permissions: Permissions,
            live_audit_ro: bool,
            live_servers: Vec<McpServer>,
            live_model: String,
            live_digest: String,
            live_context_arc: Arc<Mutex<SessionContext>>,
            live_background: Book,
        }
        let (mut plan, need_kept_context) = {
            let mut live = lock(live_arc);
            // R26-P0-02: Caller atomically reserved `(reserve_gen, reserve_rev)` with
            // `live.starting = true` when observing `live.turn == None`. Validate that our
            // reservation is STILL intact and no turn has been installed!
            if live.generation != starting_guard.reserve_gen
                || live.turn_revision != starting_guard.reserve_rev
                || !live.starting
                || live.turn.is_some()
            {
                return Err(Stop::Cancelled);
            }
            let reserve_gen = starting_guard.reserve_gen;
            let reserve_rev = starting_guard.reserve_rev;

            let had_session = live.session.is_some();
            let perms_or_servers_changed = had_session
                && (live.permissions != permissions
                    || live.servers != servers
                    || live.audit_read_only != audit_ro);
            let audit_boundary_crossed =
                perms_or_servers_changed && live.audit_read_only != audit_ro;
            let try_switch_perms = perms_or_servers_changed && !audit_boundary_crossed;
            let allowed_more = live.permissions != permissions;

            let same_after_perm = had_session
                && !audit_boundary_crossed
                && live.model == model.id
                && (live.permissions == permissions || try_switch_perms)
                && (live.servers == servers || try_switch_perms)
                && users.len() >= live.users
                && digest(&users[..live.users]) == live.digest;
            let model_changed = had_session && !audit_boundary_crossed && live.model != model.id;

            let mut resume = (live.session.is_none()
                && live.rested
                && role == Role::Coding
                && !live.agent_session.is_empty()
                && live.permissions == permissions
                && live.model == model.id
                && live.servers == servers
                && users.len() >= live.users
                && digest(&users[..live.users]) == live.digest)
                .then(|| (live.agent_session.clone(), live.users));
            let need_kept_context = live.session.is_none()
                && live.rested
                && role == Role::Coding
                && live.model == model.id;
            let kept_context = None;
            if !same_after_perm
                && model_changed
                && live.permissions == permissions
                && live.servers == servers
                && users.len() >= live.users
                && digest(&users[..live.users]) == live.digest
                && !live.agent_session.is_empty()
            {
                resume = Some((live.agent_session.clone(), live.users));
            }
            let close_existing_immediately =
                had_session && (audit_boundary_crossed || !same_after_perm);
            let existing_session = live.session.take();
            let forgotten = if audit_boundary_crossed {
                true
            } else {
                live.forgotten
            };
            (
                Phase1Plan {
                    reserve_gen,
                    reserve_rev,
                    existing_session,
                    close_existing_immediately,
                    try_switch_perms: try_switch_perms && !close_existing_immediately,
                    allowed_more,
                    resume,
                    kept_context,
                    agent_session: live.agent_session.clone(),
                    users_count: if close_existing_immediately {
                        0
                    } else {
                        live.users
                    },
                    resumed: if close_existing_immediately {
                        false
                    } else {
                        live.resumed
                    },
                    forgotten,
                    warned: live.warned,
                    told_of_advisor: if close_existing_immediately {
                        false
                    } else {
                        live.told_of_advisor
                    },
                    resumes_with: if close_existing_immediately {
                        None
                    } else {
                        live.resumes_with.take()
                    },
                    live_permissions: live.permissions,
                    live_audit_ro: live.audit_read_only,
                    live_servers: live.servers.clone(),
                    live_model: live.model.clone(),
                    live_digest: if close_existing_immediately {
                        String::new()
                    } else {
                        live.digest.clone()
                    },
                    live_context_arc: Arc::clone(&live.context),
                    live_background: Arc::clone(&live.background),
                },
                need_kept_context,
            )
        };
        if need_kept_context {
            plan.kept_context = Some(SessionContext::snapshot_unlocked(&plan.live_context_arc));
        }

        // Phase 2: ALL external session close / permission switch / driver open / send calls
        // execute strictly OUTSIDE `live_arc`!
        let mut widened = false;
        let mut active_session = plan.existing_session.take();
        let mut reset_session_state = plan.close_existing_immediately;
        if plan.close_existing_immediately {
            if let Some(mut old) = active_session.take() {
                old.close();
            }
        } else if plan.try_switch_perms
            && let Some(ref mut sess) = active_session
        {
            match sess.set_permissions_with(permissions, &servers) {
                Ok(true) => {
                    plan.live_permissions = permissions;
                    plan.live_audit_ro = audit_ro;
                    plan.live_servers.clone_from(&servers);
                    widened = plan.allowed_more && permissions == Permissions::Full;
                }
                Ok(false) => {
                    if let Some(mut old) = active_session.take() {
                        old.close();
                    }
                    reset_session_state = true;
                    plan.users_count = 0;
                    plan.resumed = false;
                    plan.forgotten = true;
                    plan.told_of_advisor = false;
                    plan.resumes_with = None;
                    plan.live_digest.clear();
                }
                Err(failure) => {
                    if let Some(mut old) = active_session.take() {
                        old.close();
                    }
                    return Err(failed(failure));
                }
            }
        }

        // Loop at most twice: initial attempt + single NoSession retry when a resumed session vanished.
        let mut live_context_new: Option<Option<Arc<dyn LiveContext>>> = None;
        let mut opened_fresh_session = false;
        let mut attempt_idx = 0u8;
        let (
            session,
            running,
            about_servers,
            unheld,
            unsent,
            final_users_count,
            final_resumed,
            final_forgotten,
            final_told_of_advisor,
            final_agent_session,
        ) = loop {
            attempt_idx += 1;
            if active_session.is_none() {
                if plan.resume.is_none() && role == Role::Coding && !plan.forgotten {
                    plan.resume = self.remembered(key).and_then(|memory| {
                        let servers_ok = memory
                            .servers_digest
                            .as_deref()
                            .is_none_or(|d| d == servers_sig);
                        (users.len() >= memory.users
                            && memory.users > 0
                            && memory.permissions == permissions
                            && servers_ok
                            && digest(&users[..memory.users]) == memory.digest)
                            .then_some((memory.id, memory.users))
                    });
                }
                let mut spec = Spec {
                    cwd: workspace.clone(),
                    model: model.id.clone(),
                    role,
                    permissions,
                    resume: plan.resume.as_ref().map(|(id, _)| id.clone()),
                    instructions: match role {
                        Role::Consult => context.system_prompt.clone(),
                        Role::Coding => String::new(),
                    },
                    mcp_servers: servers.clone(),
                };
                let mut opened = match driver.open(&spec) {
                    Ok(sess) => {
                        plan.users_count = plan.resume.as_ref().map_or(0, |(_, u)| *u);
                        plan.resumed = plan.resume.is_some();
                        plan.forgotten = false;
                        sess
                    }
                    Err(_) if spec.resume.is_some() => {
                        spec.resume = None;
                        plan.users_count = 0;
                        plan.resumed = false;
                        plan.forgotten = false;
                        driver.open(&spec).map_err(failed)?
                    }
                    Err(failure) => return Err(failed(failure)),
                };
                if role == Role::Consult
                    && options.session_id.ends_with("-arbitrator")
                    && !opened.holds_to_reading()
                {
                    opened.close();
                    return Err(Stop::Failed(format!(
                        "{} cannot guarantee read-only execution through its supported interface and cannot be used as an independent arbitrator.",
                        driver.name()
                    )));
                }
                plan.agent_session = opened.id();
                live_context_new = Some(opened.live_context());
                opened_fresh_session = true;
                plan.live_permissions = permissions;
                plan.live_audit_ro = audit_ro;
                plan.live_servers.clone_from(&servers);
                widened = permissions == Permissions::Full;
                plan.live_model = model.id.clone();
                plan.live_digest = digest(&users[..plan.users_count]);
                active_session = Some(opened);
            }
            let mut sess = active_session.take().expect("session opened above");
            if role == Role::Consult
                && options.session_id.ends_with("-arbitrator")
                && !sess.holds_to_reading()
            {
                sess.close();
                return Err(Stop::Failed(format!(
                    "{} cannot guarantee read-only execution through its supported interface and cannot be used as an independent arbitrator.",
                    driver.name()
                )));
            }

            let fresh = plan.users_count == 0;
            let from = if fresh {
                users.len().saturating_sub(trailing_users(context).max(1))
            } else {
                plan.users_count.min(users.len())
            };
            let unanswered = users.len().saturating_sub(trailing_users(context));
            let meanwhile = (!fresh && unanswered > from)
                .then(|| conversation_between(context, from, unanswered))
                .flatten();
            let from = if meanwhile.is_some() {
                unanswered
            } else {
                from
            };
            let added = &users[from..];
            let images = pictures(added);
            let mut text = match (plan.resumes_with.take(), added.is_empty()) {
                (Some(ended), true) => ended,
                (None, true) => "Continue.".to_owned(),
                (Some(ended), false) => {
                    format!("{ended}\n\nThe user has since said:\n\n{}", words(added))
                }
                (None, false) => words(added),
            };
            if let Some(meanwhile) = meanwhile {
                text = format!(
                    "While you were out of this conversation, this was said in it, by the user and another model. It is for context only: it has been dealt with.\n\n{meanwhile}\n\nThe message to act on now:\n\n{text}"
                );
            }
            if fresh && let Some(earlier) = earlier_conversation(context, added.len()) {
                text = format!(
                    "This conversation was already under way before you joined it. What was said so far, for context only:\n\n{earlier}\n\nThe message to act on now:\n\n{text}"
                );
            }
            let mut told_advisor_now = plan.told_of_advisor;
            if advised && !told_advisor_now {
                told_advisor_now = true;
                text = format!("{text}\n\n{ADVISOR_NOTE}");
            }
            let is_planning = context
                .tools
                .iter()
                .any(|tool| tool.name == crate::plannotator::SUBMIT_TOOL_NAME);
            if role == Role::Coding
                && is_planning
                && permissions == Permissions::ReadOnly
                && !crate::auto_lifecycle::is_internal_auto_prompt(&text)
            {
                text = format!("{}\n\n{text}", crate::plannotator::AGENT_PLANNING_NOTE);
            }
            let mut about_servers = Vec::new();
            let effort_owned: String = if options.thinking_level.is_empty()
                || options.thinking_level == llm::THINKING_OFF
            {
                String::new()
            } else if model.reasoning || !model.thinking_level_map.is_empty() {
                let effective = crate::stream::clamp_thinking_level(model, &options.thinking_level);
                if effective != options.thinking_level {
                    let supported = crate::stream::supported_thinking_levels(model).join(", ");
                    about_servers.push(format!(
                        "Requested thinking effort {:?} is not supported by {}/{}; using effective level {:?} (supported: {}).",
                        options.thinking_level, model.provider, model.id, effective, supported
                    ));
                }
                if effective == llm::THINKING_OFF {
                    String::new()
                } else {
                    model
                        .thinking_level_map
                        .get(&effective)
                        .and_then(|v| v.as_deref())
                        .unwrap_or(&effective)
                        .to_owned()
                }
            } else {
                options.thinking_level.clone()
            };
            let effort = effort_owned.as_str();
            if acts && !configured.is_empty() && !driver.takes_mcp_servers() {
                about_servers.push(format!(
                    "{name} uses the MCP servers set up in {name} itself: the ones set up in GoshCoder are not passed to it.",
                    name = driver.name()
                ));
            }
            let left_out = sess.mcp_left_out();
            if !left_out.is_empty() {
                about_servers.push(format!(
                    "{} was not given {}: {}.",
                    driver.name(),
                    if left_out.len() == 1 {
                        "this MCP server"
                    } else {
                        "these MCP servers"
                    },
                    left_out.join(", ")
                ));
            }
            about_servers.retain(|words| lock(&self.told_of_mcp).insert(format!("{key}|{words}")));
            let unheld = role == Role::Coding
                && permissions == Permissions::ReadOnly
                && !sess.holds_to_reading()
                && !plan.warned;
            // R27-P0-02: Resolve ALL external capability metadata (`sess.takes_images()`,
            // `driver.name()`, unsupported-image notice/prompt formatting) STRICTLY BEFORE the
            // final ownership & cancellation validation so ZERO external callbacks intervene
            // between validation and `sess.send()` / `sess.send_with()`!
            let mut unsent = None;
            let use_send_with_images = if images.is_empty() {
                false
            } else if sess.takes_images() {
                true
            } else {
                let count = images.len();
                let (pictures, were) = if count == 1 {
                    ("picture".to_owned(), "was")
                } else {
                    (format!("{count} pictures"), "were")
                };
                unsent = Some(format!(
                    "{} takes no pictures over this interface, so the {pictures} with this message {were} not passed on to it.",
                    driver.name()
                ));
                text.push_str(&format!(
                    "\n\n(The user attached {} to this message, which could not be passed on to you. Say so if you need to see {}.)",
                    if count == 1 {
                        "a picture".to_owned()
                    } else {
                        pictures
                    },
                    if count == 1 { "it" } else { "them" }
                ));
                false
            };
            // R26-P0-02 + R27-P0-02: Final cancellation & `(reserve_gen, reserve_rev, starting)`
            // revalidation IMMEDIATELY BEFORE dispatch with ZERO intervening external callbacks!
            let still_valid_before_send = !options.cancellation.is_cancelled() && {
                let live = lock(live_arc);
                live.generation == plan.reserve_gen
                    && live.turn_revision == plan.reserve_rev
                    && live.starting
            };
            if !still_valid_before_send {
                sess.close();
                return Err(Stop::Cancelled);
            }
            let sent = if use_send_with_images {
                sess.send_with(&text, &images, effort)
            } else {
                sess.send(&text, effort)
            };
            match sent {
                Ok(running) => {
                    break (
                        sess,
                        running,
                        about_servers,
                        unheld,
                        unsent,
                        users.len(),
                        plan.resumed,
                        plan.forgotten,
                        told_advisor_now,
                        plan.agent_session.clone(),
                    );
                }
                Err(failure) => {
                    let lost =
                        failure.kind == FailureKind::NoSession && plan.resumed && attempt_idx < 2;
                    sess.close();
                    if lost {
                        reset_session_state = true;
                        plan.resume = None;
                        plan.users_count = 0;
                        plan.resumed = false;
                        plan.forgotten = true;
                        plan.told_of_advisor = false;
                        plan.resumes_with = None;
                        plan.live_digest.clear();
                        continue;
                    }
                    return Err(failed(failure));
                }
            }
        };

        let turn = Arc::new(Turn {
            state: Mutex::new(TurnState::default()),
            changed: Condvar::new(),
            control: running.control,
            prefix: driver.prefix(),
            role,
            permissions,
            agent: driver.name(),
            workspace,
            abandoned: AtomicBool::new(false),
            later: AtomicBool::new(false),
            model: format!("{}/{}", model.provider, model.id),
            windows: Arc::clone(&self.windows),
            context: (role == Role::Coding).then(|| Arc::clone(&plan.live_context_arc)),
            context_generation: std::sync::atomic::AtomicU64::new(
                lock(&plan.live_context_arc).generation,
            ),
            background: Arc::clone(&plan.live_background),
            resumes: Mutex::new(None),
        });
        // R26-P0-01: Fetch `session.background()` strictly OUTSIDE `Live` so `Bridge::watch`
        // can reuse the cached handle without ever invoking external callbacks under `Live`!
        let background_ends_new = session.background();
        if let Some(ends) = background_ends_new.as_ref() {
            for end in ends.take() {
                turn.apply(Event::BackgroundFinished(end));
            }
        }
        // R28-P1-10: Query `driver.provider()` strictly OUTSIDE `self.told_of_billing` mutex!
        let driver_provider = driver.provider();
        let billing_note = if role == Role::Coding {
            let note = lock(&self.billing).clone();
            let already_told = lock(&self.told_of_billing).contains(driver_provider);
            if !already_told { note } else { None }
        } else {
            None
        };
        if unheld {
            turn.apply(Event::Notice(format!(
                "{} has no read-only mode over this interface. It has been told to change nothing while the plan is made, and anything it asks to do is refused, but a change it makes without asking cannot be stopped from here.",
                driver.name()
            )));
        }
        if let Some(unsent) = unsent {
            turn.apply(Event::Notice(unsent));
        }
        for words in about_servers {
            turn.apply(Event::Notice(words));
        }
        if widened && role == Role::Coding {
            turn.apply(Event::Notice(format!(
                "{} is running with full permissions: every tool is allowed and nothing is asked first, in its own mode for that, whose safeguards are all there is. `/permissions ask` turns this off.",
                driver.name()
            )));
        }

        // Phase 3: Reacquire `live_arc` and validate ownership `(reserve_gen, reserve_rev)`!
        // R30-P0-02C: Collect displaced `Arc<dyn LiveContext>` and evicted `SessionContext`
        // handles BEFORE releasing `live` so external destructors NEVER run under bridge locks!
        let mut displaced_live_sources: Vec<Arc<dyn LiveContext>> = Vec::new();
        let mut evicted_contexts: Vec<Arc<Mutex<SessionContext>>> = Vec::new();
        let mut displaced_bg_ends: Option<Arc<dyn BackgroundEnds>> = None;
        let mut displaced_old_turn: Option<Arc<Turn>> = None;
        let mut displaced_old_session: Option<Box<dyn Session>> = None;
        let committed_res = {
            let mut live = lock(live_arc);
            if live.generation != plan.reserve_gen
                || live.turn_revision != plan.reserve_rev
                || !live.starting
            {
                Err(session)
            } else {
                live.starting = false;
                if reset_session_state {
                    lock(&live.background).clear();
                    if !opened_fresh_session {
                        let mut ctx = lock(&live.context);
                        if let Some(old_src) = ctx.source.take() {
                            displaced_live_sources.push(old_src);
                        }
                        let next_gen = ctx.generation.wrapping_add(1);
                        *ctx = SessionContext {
                            generation: next_gen,
                            ..SessionContext::default()
                        };
                    }
                }
                if let Some(live_ctx_src) = live_context_new
                    && role == Role::Coding
                {
                    let mut ctx = lock(&live.context);
                    if let Some(old_src) = ctx.source.take() {
                        displaced_live_sources.push(old_src);
                    }
                    // R26-P2-03: Bump context generation whenever a newly opened session assumes
                    // context ownership so any delayed detached-rest snapshot cannot overwrite it!
                    ctx.generation = ctx.generation.wrapping_add(1);
                    ctx.model = model.id.clone();
                    ctx.source = live_ctx_src;
                    ctx.fallback = if final_resumed {
                        plan.kept_context.unwrap_or_default()
                    } else {
                        ContextUsage::default()
                    };
                    drop(ctx);
                    let mut contexts = lock(&self.contexts);
                    contexts.insert(key.to_owned(), Arc::clone(&live.context));
                    while contexts.len() > 128 {
                        let Some(first) = contexts.keys().find(|k| k.as_str() != key).cloned()
                        else {
                            break;
                        };
                        if let Some(evicted) = contexts.remove(&first) {
                            evicted_contexts.push(evicted);
                        }
                    }
                }
                // R27-P2-02: Bind the committed turn to the final `SessionContext.generation`
                // BEFORE launching the event pump so any later session bump isolates stale events!
                turn.context_generation
                    .store(lock(&live.context).generation, Ordering::Release);
                live.agent_session = final_agent_session;
                displaced_old_session = live.session.replace(session);
                displaced_bg_ends =
                    std::mem::replace(&mut live.background_ends, background_ends_new);
                live.permissions = plan.live_permissions;
                live.audit_read_only = plan.live_audit_ro;
                live.servers = plan.live_servers;
                live.model = plan.live_model;
                live.users = final_users_count;
                live.digest = digest(users);
                live.resumed = final_resumed;
                live.forgotten = final_forgotten;
                live.rested = false;
                live.told_of_advisor = final_told_of_advisor;
                if unheld {
                    live.warned = true;
                }
                displaced_old_turn = live.turn.replace(Arc::clone(&turn));
                live.turn_revision = live.turn_revision.wrapping_add(1);
                let out_gen = live.generation;
                let out_rev = live.turn_revision;
                let remember_payload = (role == Role::Coding).then(|| {
                    (
                        live.agent_session.clone(),
                        live.users,
                        live.digest.clone(),
                        live.permissions,
                        servers_digest(&live.servers),
                    )
                });
                self.track_turn(key, Some(&turn));
                starting_guard.committed = true;
                Ok((out_gen, out_rev, remember_payload))
            }
        };
        drop(displaced_live_sources);
        drop(evicted_contexts);
        drop(displaced_bg_ends);
        drop(displaced_old_turn);
        if let Some(mut old_sess) = displaced_old_session {
            old_sess.close();
        }
        let (out_gen, out_rev, remember_payload) = match committed_res {
            Ok(tuple) => tuple,
            Err(mut discarded_session) => {
                // Concurrent close/rest/supersede invalidated our reservation while unlocked!
                let _ = turn.control.interrupt();
                discarded_session.close();
                return Err(Stop::Cancelled);
            }
        };
        if let Some((agent_sess, rem_users, rem_digest, rem_perms, s_digest)) = remember_payload
            && let Err(err) = self.remember_checked(
                key,
                &agent_sess,
                rem_users,
                &rem_digest,
                rem_perms,
                &s_digest,
            )
        {
            // R26-P1-12: Surface remembered-session persistence failures as an explicit turn notice
            // instead of silently discarding write/rename/corrupt-file errors!
            turn.apply(Event::Notice(format!(
                "Warning: failed to persist remembered agent session ({err})."
            )));
        }
        Ok((
            StartedTurn {
                turn,
                events: running.events,
                driver_name: driver.name(),
                driver_provider: driver.provider(),
                billing_note,
            },
            out_gen,
            out_rev,
        ))
    }

    /// R24-P0-02: Completes turn startup strictly OUTSIDE `Live`, invoking any external
    /// `BillingNote` callback with ZERO per-session mutex held and then spawning the event pump.
    fn launch_started_turn_unlocked(&self, started: StartedTurn) {
        let StartedTurn {
            turn,
            events,
            driver_name,
            driver_provider,
            billing_note,
        } = started;
        if let Some(note) = billing_note
            && let Some(words) = note(driver_provider)
        {
            lock(&self.told_of_billing).insert(driver_provider.to_owned());
            turn.apply(Event::Notice(words));
        }
        let pump = Arc::clone(&turn);
        thread::spawn(move || {
            for event in events {
                let last = matches!(event, Event::Finished(_));
                pump.apply(event);
                if last {
                    return;
                }
            }
            // The channel closed with the turn still open: the agent is gone.
            pump.abandoned.store(true, Ordering::Release);
            pump.apply(Event::Finished(Finish::failed(Failure::other(format!(
                "{driver_name} stopped answering in the middle of the turn."
            )))));
        });
    }

    /// Writes what the turn has produced since the last call, and returns at
    /// the next tool call or the end of the turn.
    fn next_step(
        &self,
        turn: &Arc<Turn>,
        cancellation: &agent::CancellationToken,
        sink: &mut dyn Sink,
    ) -> Result<Step, Stop> {
        let mut state = lock(&turn.state);
        // Whether this message has text yet: what an agent puts between two
        // of its messages is not put before the first line of one of ours.
        let mut began = false;
        loop {
            // Hand on what there is, in order, up to and including the next
            // run of tool calls.
            while state.next < state.pieces.len() {
                let last = state.next + 1 == state.pieces.len();
                let written = state.written;
                let (delta, thinking) = match &state.pieces[state.next] {
                    Piece::Text(text) => {
                        (text.get(written..).unwrap_or_default().to_owned(), false)
                    }
                    Piece::Thinking(text) => {
                        (text.get(written..).unwrap_or_default().to_owned(), true)
                    }
                    Piece::Tool(_) => {
                        let mut started = Vec::new();
                        let mut started_indices = Vec::new();
                        while let Some(Piece::Tool(index)) = state.pieces.get(state.next) {
                            let index = *index;
                            state.tools[index].handed = true;
                            started_indices.push(index);
                            started.push(state.tools[index].start.clone());
                            state.next += 1;
                        }
                        state.written = 0;
                        // R25-P1-08 + R26-P1-10: Keep `PublishingToolsGuard` active across
                        // collision-free ID allocation, `self.calls` insertion, AND the entire
                        // `sink.tool()` delivery + error rollback so no observer can ever witness
                        // an unobserved gap during normal publication OR `sink.tool` failure!
                        let pub_count = started.len();
                        state.publishing_tools = state.publishing_tools.saturating_add(pub_count);
                        let existing_turn_ids: BTreeSet<String> = state
                            .tools
                            .iter()
                            .filter_map(|t| t.published_id.clone())
                            .collect();
                        drop(state);
                        let pub_guard = PublishingToolsGuard {
                            turn,
                            count: pub_count,
                            active: true,
                        };
                        let mut prepared: Vec<(usize, String, String, BTreeMap<String, Value>)> =
                            Vec::with_capacity(started.len());
                        {
                            let mut calls = lock(&self.calls);
                            let mut batch_ids = existing_turn_ids;
                            for (&idx, start) in started_indices.iter().zip(started.iter()) {
                                let base = call_id(&start.id);
                                let id = if !calls.contains_key(&base) && !batch_ids.contains(&base)
                                {
                                    base
                                } else {
                                    loop {
                                        let seq =
                                            self.next_call_seq.fetch_add(1, Ordering::Relaxed) + 1;
                                        let prefix: String = base.chars().take(48).collect();
                                        let cand = format!("{prefix}_{seq}");
                                        if !calls.contains_key(&cand) && !batch_ids.contains(&cand)
                                        {
                                            break cand;
                                        }
                                    }
                                };
                                batch_ids.insert(id.clone());
                                calls.insert(
                                    id.clone(),
                                    PendingCall {
                                        turn: Arc::clone(turn),
                                        tool_index: idx,
                                    },
                                );
                                let (name, arguments) = recorded(turn.prefix, start);
                                prepared.push((idx, id, name, arguments));
                            }
                        }
                        {
                            let mut st = lock(&turn.state);
                            for (idx, id, _, _) in &prepared {
                                st.tools[*idx].published_id = Some(id.clone());
                            }
                        }
                        for (pos, (_idx, id, name, arguments)) in prepared.iter().enumerate() {
                            if let Err(err) = sink.tool(id, name, arguments.clone()) {
                                // R26-P1-10: Reset `handed = false` FIRST (while `pub_guard` is
                                // STILL alive!), then ownership-checked remove from `self.calls`,
                                // and ONLY drop `pub_guard` on return!
                                {
                                    let mut st = lock(&turn.state);
                                    for (rem_idx, _, _, _) in &prepared[pos..] {
                                        st.tools[*rem_idx].handed = false;
                                        st.tools[*rem_idx].published_id = None;
                                    }
                                }
                                let mut removed_calls = Vec::new();
                                {
                                    let mut calls = lock(&self.calls);
                                    for (rem_idx, rem_id, _, _) in &prepared[pos..] {
                                        let owned = calls.get(rem_id).is_some_and(|entry| {
                                            Arc::ptr_eq(&entry.turn, turn)
                                                && entry.tool_index == *rem_idx
                                        });
                                        if owned && let Some(removed) = calls.remove(rem_id) {
                                            removed_calls.push(removed);
                                        }
                                    }
                                }
                                drop(removed_calls);
                                drop(pub_guard);
                                return Err(Stop::Failed(err));
                            }
                        }
                        drop(pub_guard);
                        return Ok(Step::Tools);
                    }
                };
                if !delta.is_empty() {
                    state.written += delta.len();
                    if !last {
                        state.next += 1;
                        state.written = 0;
                    }
                    // R23-P0-03 + R24-P0-03: Drop `turn.state` strictly BEFORE invoking
                    // `sink.thinking` or `sink.text`, and upon reacquiring ALWAYS loop back
                    // (NEVER break on the stale pre-callback `last`!) so any text/thinking/tool
                    // events arriving during the unlocked callback are delivered before `finish`!
                    drop(state);
                    if thinking {
                        sink.thinking(&delta).map_err(Stop::Failed)?;
                    } else {
                        let words = if began {
                            delta.as_str()
                        } else {
                            delta.trim_start_matches('\n')
                        };
                        if !words.is_empty() {
                            began = true;
                            sink.text(words).map_err(Stop::Failed)?;
                        }
                    }
                    state = lock(&turn.state);
                    continue;
                }
                // The last piece may still be growing.
                if last {
                    break;
                }
                state.next += 1;
                state.written = 0;
            }
            if let Some(finish) = state.finish.clone() {
                // R23-P0-03: Drop `turn.state` strictly BEFORE invoking `sink.usage(...)`!
                drop(state);
                sink.usage(finish.usage);
                return match finish.outcome {
                    Outcome::Completed => Ok(Step::Done),
                    Outcome::Cancelled => Err(Stop::Cancelled),
                    Outcome::Failed(failure) => Err(Stop::Failed(failure.message)),
                };
            }
            if !state.asks.is_empty() {
                let ask = state.asks.remove(0);
                drop(state);
                self.settle(turn, &ask, cancellation);
                state = lock(&turn.state);
                continue;
            }
            if cancellation.is_cancelled() {
                if Turn::overdue(&state, self.interrupt_grace) {
                    return Err(Stop::Cancelled);
                }
                drop(state);
                turn.interrupt();
                state = lock(&turn.state);
            }
            state = turn.wait(state);
        }
    }

    /// The "execution" of a mirrored tool call: waiting for the agent's own.
    fn await_call(
        &self,
        id: &str,
        cancellation: &agent::CancellationToken,
        update: &agent::ToolUpdate,
    ) -> Result<agent::ToolResult, String> {
        let Some(entry) = lock(&self.calls).get(id).cloned() else {
            return Err(
                "This call was made by an agent session that is no longer running.".to_owned(),
            );
        };
        let PendingCall { turn, tool_index } = entry;
        let finish = |result: Result<agent::ToolResult, String>| {
            // R26-P1-10: Ownership-checked removal ensures a stale awaiter can never remove a
            // newer entry sharing an ID slot (dropping `PendingCall` strictly outside `calls`!).
            let removed = {
                let mut calls = lock(&self.calls);
                if calls
                    .get(id)
                    .is_some_and(|e| Arc::ptr_eq(&e.turn, &turn) && e.tool_index == tool_index)
                {
                    calls.remove(id)
                } else {
                    None
                }
            };
            drop(removed);
            result
        };
        let mut shown = 0;
        let mut state = lock(&turn.state);
        loop {
            let Some(tool) = state.tools.get(tool_index) else {
                return finish(Err("The agent no longer knows this call.".to_owned()));
            };
            if let Some(end) = tool.end.clone() {
                let activity = tool.start.activity.clone();
                let interrupted = state.interrupted_at.is_some();
                drop(state);
                let mut details = Map::new();
                details.insert("agent".to_owned(), json!(turn.agent));
                details.insert("activity".to_owned(), activity.to_value());
                if !end.diff.is_empty() {
                    details.insert("diff".to_owned(), json!(end.diff));
                }
                if end.background {
                    details.insert(BACKGROUND_DETAIL.to_owned(), json!(true));
                }
                let output = if end.output.trim().is_empty() {
                    if end.is_error && interrupted {
                        "Interrupted.".to_owned()
                    } else if end.is_error {
                        "The call failed without output.".to_owned()
                    } else {
                        "Done.".to_owned()
                    }
                } else {
                    end.output
                };
                return finish(if end.is_error {
                    Err(output)
                } else {
                    Ok(agent::ToolResult {
                        content: vec![llm::ContentBlock::text(output)],
                        details: Some(Value::Object(details)),
                        ..agent::ToolResult::default()
                    })
                });
            }
            if tool.output.len() > shown {
                let output = tool.output.clone();
                shown = output.len();
                drop(state);
                update(agent::ToolResult::text(output));
                state = lock(&turn.state);
                continue;
            }
            if let Some(turn_end) = &state.finish {
                let message = match &turn_end.outcome {
                    Outcome::Cancelled => "Operation aborted".to_owned(),
                    Outcome::Failed(failure) => failure.message.clone(),
                    Outcome::Completed => {
                        "The agent's turn ended before this call reported a result.".to_owned()
                    }
                };
                return finish(Err(message));
            }
            if !state.asks.is_empty() {
                // This call's own request first, then anything else waiting.
                let index = state
                    .asks
                    .iter()
                    .position(|ask| ask.tool.as_deref().map(call_id).as_deref() == Some(id))
                    .unwrap_or(0);
                let ask = state.asks.remove(index);
                drop(state);
                self.settle(&turn, &ask, cancellation);
                state = lock(&turn.state);
                continue;
            }
            if cancellation.is_cancelled() {
                if Turn::overdue(&state, self.interrupt_grace) {
                    return finish(Err("Operation aborted".to_owned()));
                }
                drop(state);
                turn.interrupt();
                state = lock(&turn.state);
            }
            state = turn.wait(state);
        }
    }

    /// Gets an answer for `ask` and gives it to the agent. Never leaves the
    /// agent waiting: with nobody to ask, the answer is no.
    fn settle(&self, turn: &Turn, ask: &Ask, cancellation: &agent::CancellationToken) {
        let asker = lock(&self.asker).clone();
        let approval = matches!(ask.kind, AskKind::Approval(_));
        let reply = match (turn.role, asker) {
            (Role::Consult, _) => decline(
                ask,
                "This session is a consultation: it may read and answer, not act.",
            ),
            // While a plan is being made nothing is allowed; a question is
            // still the user's to answer.
            (Role::Coding, _) if approval && turn.permissions == Permissions::ReadOnly => decline(
                ask,
                "A plan is being made: nothing may be changed until it is approved.",
            ),
            (Role::Coding, Some(asker)) => match asker(ask, cancellation) {
                Reply::Dismissed => decline(ask, "The user declined."),
                reply => reply,
            },
            (Role::Coding, None) => {
                let subject = ask.detail.lines().next().unwrap_or_default();
                turn.apply(Event::Notice(format!(
                    "A step needed an answer ({} {subject}) and nobody is here to give one in a non-interactive run, so it was declined.",
                    ask.title
                )));
                decline(
                    ask,
                    "Nobody is available to answer: this is a non-interactive run.",
                )
            }
        };
        if let Err(failure) = turn.control.reply(ask, &reply) {
            turn.apply(Event::Notice(format!(
                "The answer to \"{}\" did not reach {}: {failure}",
                ask.title, turn.agent
            )));
        }
    }

    // -- Remembering agent sessions ------------------------------------------

    fn remembered(&self, key: &str) -> Option<Memory> {
        // R29-P1-03: Refuse to resume any key/source suffix quarantined after mutated external
        // compaction until a genuinely fresh external session replaces it!
        {
            let q_keys = lock(&self.quarantined_keys);
            if q_keys.contains(key)
                || q_keys
                    .iter()
                    .any(|q| q.starts_with('|') && key.ends_with(q.as_str()))
            {
                return None;
            }
        }
        let path = lock(&self.memory).clone()?;
        let text = fs::read_to_string(path).ok()?;
        let entries = serde_json::from_str::<Value>(&text).ok()?;
        let entry = entries.get("sessions")?.get(key)?;
        let id = entry.get("id")?.as_str()?.to_owned();
        if lock(&self.quarantined_session_ids).contains(&id) {
            return None;
        }
        if entries
            .get("quarantinedIds")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(id.as_str())))
        {
            return None;
        }
        Some(Memory {
            id,
            users: usize::try_from(entry.get("users")?.as_u64()?).ok()?,
            digest: entry.get("digest")?.as_str()?.to_owned(),
            permissions: Permissions::stored(
                entry
                    .get("permissions")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            servers_digest: entry
                .get("serversDigest")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// R26-P1-12: Serializes the full read-merge-write per destination path across threads AND
    /// OS processes, uses unique temporary files, preserves any unreadable/corrupt existing
    /// document untouched, records the last error, and returns explicit persistence errors.
    pub(crate) fn remember_checked(
        &self,
        key: &str,
        id: &str,
        users: usize,
        digest: &str,
        permissions: Permissions,
        servers_digest: &str,
    ) -> Result<(), String> {
        if lock(&self.quarantined_session_ids).contains(id) {
            return Ok(());
        }
        let Some(path) = lock(&self.memory).clone() else {
            return Ok(());
        };
        if id.is_empty() || key.ends_with("|unsaved") {
            return Ok(());
        }
        let res = with_private_file_lock(&path, || {
            let (mut sessions, quarantined_ids) = match fs::read_to_string(&path) {
                Ok(text) => {
                    let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "refusing to overwrite unreadable/corrupt remembered sessions {}: {e}",
                                path.display()
                            ),
                        )
                    })?;
                    let Some(obj) = parsed.get("sessions").and_then(Value::as_object) else {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "refusing to overwrite remembered sessions {} missing `sessions` object",
                                path.display()
                            ),
                        ));
                    };
                    let q_ids: Vec<String> = parsed
                        .get("quarantinedIds")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    (obj.clone(), q_ids)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Map::new(), Vec::new()),
                Err(err) => return Err(err),
            };
            if quarantined_ids.iter().any(|q| q == id) {
                return Ok(());
            }
            sessions.insert(
                key.to_owned(),
                json!({
                    "id": id,
                    "users": users,
                    "digest": digest,
                    "at": now_millis(),
                    "permissions": permissions.as_str(),
                    "serversDigest": servers_digest,
                }),
            );
            // Oldest out first.
            while sessions.len() > REMEMBERED_SESSIONS {
                let oldest = sessions
                    .iter()
                    .min_by_key(|(_, entry)| entry.get("at").and_then(Value::as_i64).unwrap_or(0))
                    .map(|(key, _)| key.clone());
                match oldest {
                    Some(key) => sessions.remove(&key),
                    None => break,
                };
            }
            // R31-P1-05A: NEVER evict quarantined external session IDs above 256 on ordinary
            // remembered-session persistence! Every mutated external ID remains durably banned.
            let document = if quarantined_ids.is_empty() {
                json!({"version": 1, "sessions": sessions})
            } else {
                json!({"version": 1, "sessions": sessions, "quarantinedIds": quarantined_ids})
            };
            let text = serde_json::to_string_pretty(&document).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("serialize remembered sessions: {e}"),
                )
            })?;
            write_private_unlocked(&path, &text)
        })
        .map_err(|e| format!("persist remembered sessions {}: {e}", path.display()));
        match res {
            Ok(()) => {
                // A genuinely fresh non-quarantined external session has now been established for
                // `key`; lift only key-level suppression while keeping old mutated IDs quarantined!
                let mut q_keys = lock(&self.quarantined_keys);
                q_keys.remove(key);
                q_keys.retain(|q| !(q.starts_with('|') && key.ends_with(q.as_str())));
                *lock(&self.last_memory_error) = None;
                Ok(())
            }
            Err(err) => {
                *lock(&self.last_memory_error) = Some(err.clone());
                Err(err)
            }
        }
    }
}

/// R29-P1-03: Durably removes quarantined coding session keys from the remembered-sessions store
/// and appends their external session IDs to `quarantinedIds` so even after a restart a mutated
/// external conversation can never be silently resumed!
fn persist_quarantined_coding_sessions(cleanup: &QuarantineMemoryCleanup) -> std::io::Result<()> {
    let mut newly_quarantined_ids = cleanup.agent_session_ids.clone();
    let res = with_private_file_lock(&cleanup.path, || {
        let (mut sessions, mut quarantined_ids) = match fs::read_to_string(&cleanup.path) {
            Ok(text) => {
                let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("parse remembered sessions {}: {e}", cleanup.path.display()),
                    )
                })?;
                let Some(obj) = parsed.get("sessions").and_then(Value::as_object) else {
                    return Ok(());
                };
                let q_ids: Vec<String> = parsed
                    .get("quarantinedIds")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                (obj.clone(), q_ids)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if newly_quarantined_ids.is_empty() {
                    return Ok(());
                }
                (Map::new(), Vec::new())
            }
            Err(err) => return Err(err),
        };
        let matching_keys: Vec<String> = sessions
            .keys()
            .filter(|k| {
                cleanup.keys.iter().any(|target| target == *k)
                    || cleanup
                        .source_session_suffix
                        .as_deref()
                        .is_some_and(|suf| k.ends_with(suf))
            })
            .cloned()
            .collect();
        for k in matching_keys {
            if let Some(removed) = sessions.remove(&k)
                && let Some(ext_id) = removed.get("id").and_then(Value::as_str)
                && !ext_id.trim().is_empty()
                && !newly_quarantined_ids
                    .iter()
                    .any(|existing| existing == ext_id)
            {
                newly_quarantined_ids.push(ext_id.to_owned());
            }
        }
        for id in &newly_quarantined_ids {
            if !id.trim().is_empty() && !quarantined_ids.iter().any(|q| q == id) {
                quarantined_ids.push(id.clone());
            }
        }
        // R30-P1-05: Never silently evict quarantined external session IDs!
        let document = json!({
            "version": 1,
            "sessions": sessions,
            "quarantinedIds": quarantined_ids,
        });
        let text = serde_json::to_string_pretty(&document).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("serialize quarantined remembered sessions: {e}"),
            )
        })?;
        write_private_unlocked(&cleanup.path, &text)
    });
    if !newly_quarantined_ids.is_empty() {
        let mut sink = lock(&cleanup.quarantined_ids_sink);
        for id in newly_quarantined_ids {
            sink.insert(id);
        }
    }
    res
}

struct Memory {
    id: String,
    users: usize,
    digest: String,
    permissions: Permissions,
    servers_digest: Option<String>,
}

fn servers_digest(servers: &[McpServer]) -> String {
    let mut hasher = Sha256::new();
    for s in servers {
        hasher.update(s.name.as_bytes());
        hasher.update(b"\0");
        match &s.transport {
            crate::mcp_config::Transport::Stdio {
                command, args, env, ..
            } => {
                hasher.update(b"stdio\0");
                hasher.update(command.as_bytes());
                for a in args {
                    hasher.update(b"\0");
                    hasher.update(a.as_bytes());
                }
                if let Some(tools) = env.get(crate::agents_relay::TOOLS_ENVIRONMENT) {
                    hasher.update(b"\0tools=");
                    hasher.update(tools.as_bytes());
                }
            }
            crate::mcp_config::Transport::Http { url, .. } => {
                hasher.update(b"http\0");
                hasher.update(url.as_bytes());
            }
            crate::mcp_config::Transport::Sse { url, .. } => {
                hasher.update(b"sse\0");
                hasher.update(url.as_bytes());
            }
        }
        hasher.update(b"\n");
    }
    let out = hasher.finalize();
    out[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// What the user saved for every session: full permissions when they chose
/// that "always", in the interface; asking otherwise. The file is the
/// user's own, in their agent directory. Nothing in a project is ever read
/// for this, so a repository cannot switch it on.
pub fn saved_permissions(path: &Path) -> Permissions {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|saved| {
            saved
                .get("permissions")
                .and_then(Value::as_str)
                .and_then(Permissions::parse)
        })
        .unwrap_or(Permissions::Ask)
}

/// Saves the level for every session: [`saved_permissions`] reads it back.
/// Only the two levels a user can choose are kept.
pub fn save_permissions(path: &Path, permissions: Permissions) -> std::io::Result<()> {
    let permissions = match permissions {
        Permissions::Full => Permissions::Full,
        _ => Permissions::Ask,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_private(
        path,
        &format!("{}\n", json!({"permissions": permissions.as_str()})),
    )
}

fn private_file_in_proc_mutex(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let key = match path.file_name() {
        Some(name) => canonical_parent.join(name),
        None => canonical_parent,
    };
    let map_lock = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut map = lock(map_lock);
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

fn with_private_file_lock<T>(
    path: &Path,
    f: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let in_proc = private_file_in_proc_mutex(path);
    let _in_proc_guard = lock(&in_proc);
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let mut lock_opts = fs::OpenOptions::new();
    lock_opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        lock_opts.mode(0o600);
    }
    let lock_file = lock_opts.open(&lock_path)?;
    lock_file.lock()?;
    let res = f();
    let _ = lock_file.unlock();
    res
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    with_private_file_lock(path, || write_private_unlocked(path, text))
}

fn write_private_unlocked(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("private");
    let mut chosen_tmp = None;
    let mut file = None;
    for _ in 0..32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{}.{seq}.tmp", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                chosen_tmp = Some(candidate);
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (temporary, mut tmp_file) = match (chosen_tmp, file) {
        (Some(p), Some(f)) => (p, f),
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate unique private temporary file",
            ));
        }
    };
    if let Err(err) = tmp_file
        .write_all(text.as_bytes())
        .and_then(|()| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    drop(tmp_file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600));
    }
    let rename_res = {
        #[cfg(windows)]
        {
            let mut last_err = None;
            let mut ok = false;
            for attempt in 0..10 {
                match fs::rename(&temporary, path) {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::PermissionDenied
                                | std::io::ErrorKind::AlreadyExists
                        ) && attempt < 9 =>
                    {
                        last_err = Some(e);
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            if ok {
                Ok(())
            } else {
                Err(last_err.unwrap_or_else(|| {
                    std::io::Error::other("rename private temporary file failed")
                }))
            }
        }
        #[cfg(not(windows))]
        {
            fs::rename(&temporary, path)
        }
    };
    if let Err(err) = rename_res {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The process-wide bridge

static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();

/// Installs the bridge the provider layer and the interface use. The first
/// call wins; later ones return what is installed.
pub fn install(bridge: Bridge) -> Arc<Bridge> {
    Arc::clone(BRIDGE.get_or_init(|| Arc::new(bridge)))
}

#[cfg(test)]
thread_local! {
    static TEST_PROCESS_BRIDGE: std::cell::RefCell<Option<Arc<Bridge>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ScopedTestProcessBridge {
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(test)]
impl Drop for ScopedTestProcessBridge {
    fn drop(&mut self) {
        TEST_PROCESS_BRIDGE.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Installs a thread-scoped override behind [`bridge()`] so parallel unit tests can exercise the
/// real process-bridge lookup path without mutating the global `OnceLock` or leaking into sibling
/// test threads.
#[cfg(test)]
pub(crate) fn install_scoped_process_bridge_for_test(
    bridge: Arc<Bridge>,
) -> ScopedTestProcessBridge {
    TEST_PROCESS_BRIDGE.with(|slot| *slot.borrow_mut() = Some(bridge));
    ScopedTestProcessBridge {
        _not_send: std::marker::PhantomData,
    }
}

/// The installed bridge.
pub fn bridge() -> Option<Arc<Bridge>> {
    #[cfg(test)]
    if let Some(b) = TEST_PROCESS_BRIDGE.with(|slot| slot.borrow().clone()) {
        return Some(b);
    }
    BRIDGE.get().cloned()
}

/// Installs the bridge with every agent GoshCoder knows how to drive, each
/// looked for through `lookup`.
pub fn install_default(lookup: Lookup) -> Arc<Bridge> {
    if let Some(bridge) = bridge() {
        return bridge;
    }
    let notes = model_notes(crate::config::agent_models_path());
    let mut drivers: Vec<Arc<dyn Driver>> = vec![Arc::new(
        crate::agents_muse::MuseDriver::new(Arc::clone(&lookup)).noting(Arc::clone(&notes)),
    )];
    // Every agent that speaks the Agent Client Protocol.
    drivers.extend(crate::agents_acp::PROFILES.into_iter().map(|profile| {
        Arc::new(
            crate::agents_acp::AcpDriver::installed(profile, Arc::clone(&lookup))
                .noting(Arc::clone(&notes)),
        ) as Arc<dyn Driver>
    }));
    drivers.push(Arc::new(
        crate::agents_codex::CodexDriver::new(Arc::clone(&lookup)).noting(Arc::clone(&notes)),
    ));
    drivers.push(Arc::new(crate::agents_claude::ClaudeDriver::new(
        Arc::clone(&lookup),
    )));
    let bridge = Bridge::new(drivers);
    bridge.set_memory(Some(crate::config::agent_sessions_path()));
    install(bridge)
}

// ---------------------------------------------------------------------------
// The models agents say they offer

/// Told the models an agent lists, `(id, name)`, whenever it lists them.
pub type ModelNotes = Arc<dyn Fn(&str, &[(String, String)]) + Send + Sync>;

/// Models kept per provider, and how long an id or a name may be.
const NOTED_MODELS: usize = 100;
const NOTED_NAME: usize = 200;

/// [`ModelNotes`] that keeps what agents list in `path`, where the catalog
/// reads it ([`noted_models`]).
pub fn model_notes(path: PathBuf) -> ModelNotes {
    Arc::new(move |provider, models| note_models(&path, provider, models))
}

/// Records the models `provider`'s agent offers, replacing what it listed
/// before. An empty list is not a list.
pub fn note_models(path: &Path, provider: &str, models: &[(String, String)]) {
    let usable = |text: &str| {
        !text.trim().is_empty()
            && text.chars().count() <= NOTED_NAME
            && !text.chars().any(char::is_control)
    };
    let listed = models
        .iter()
        .filter(|(id, _)| usable(id) && id != DEFAULT_MODEL)
        .take(NOTED_MODELS)
        .map(|(id, name)| {
            let name = if usable(name) {
                name.as_str()
            } else {
                id.as_str()
            };
            json!({"id": id, "name": name})
        })
        .collect::<Vec<_>>();
    if listed.is_empty() {
        return;
    }
    let mut providers = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("providers").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    let listed = Value::Array(listed);
    // Most sessions list what the last one did.
    if providers.get(provider) == Some(&listed) {
        return;
    }
    providers.insert(provider.to_owned(), listed);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&json!({"version": 1, "providers": providers})) {
        let _ = write_private(path, &text);
    }
}

/// What [`note_models`] kept: for each provider, `(id, name)` in the order
/// its agent listed them.
pub fn noted_models(path: &Path) -> BTreeMap<String, Vec<(String, String)>> {
    let Some(providers) = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("providers").and_then(Value::as_object).cloned())
    else {
        return BTreeMap::new();
    };
    providers
        .into_iter()
        .map(|(provider, models)| {
            let models = models
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|model| {
                    let id = model.get("id")?.as_str()?.to_owned();
                    let name = model
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_owned();
                    Some((id, name))
                })
                .collect();
            (provider, models)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Names, cards and context

/// Prefixes mirrored tool calls are recorded under, for reading a log
/// without a bridge.
pub const PREFIXES: [&str; 11] = [
    crate::agents_muse::PREFIX,
    crate::agents_claude::PREFIX,
    crate::agents_acp::PREFIX,
    crate::agents_acp::COPILOT_PREFIX,
    crate::agents_acp::KIRO_PREFIX,
    crate::agents_acp::KIMI_PREFIX,
    crate::agents_acp::VIBE_PREFIX,
    crate::agents_acp::OPENCODE_PREFIX,
    crate::agents_acp::GROK_PREFIX,
    crate::agents_acp::DEVIN_PREFIX,
    crate::agents_codex::PREFIX,
];

/// What a recorded call of an agent's says about work left running.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Background {
    /// An ordinary call: it ran and ended.
    No,
    /// The agent moved the command to the background and went on. The call
    /// is recorded as begun; whatever it printed so far is not a result.
    Started,
    /// How a call that was left running ended: `call` is the recorded id of
    /// the call that started it. `confirmed` is false when its end was never
    /// reported and the wait for it was given up.
    Ended { call: String, confirmed: bool },
}

/// The argument a recorded call carries when it reports the end of one that
/// was left running: the recorded id of that call.
pub const BACKGROUND_OF: &str = "background_of";
/// With [`BACKGROUND_OF`]: false when the end was never reported.
pub const BACKGROUND_CONFIRMED: &str = "background_confirmed";
/// The detail a recorded result carries when the call goes on running.
pub const BACKGROUND_DETAIL: &str = "background";

/// Reads [`Background`] from a recorded call's arguments and result. An
/// agent's own argument for running a command in the background
/// (`run_in_background`, as Claude Code's shell tool has it) counts as a
/// start: the result that comes back at once is not the command's.
pub fn background_of(
    arguments: &BTreeMap<String, Value>,
    result: Option<&agent::ToolResult>,
) -> Background {
    if let Some(call) = arguments.get(BACKGROUND_OF).and_then(Value::as_str) {
        return Background::Ended {
            call: call.to_owned(),
            confirmed: arguments.get(BACKGROUND_CONFIRMED).and_then(Value::as_bool) != Some(false),
        };
    }
    let flagged = result
        .and_then(|result| result.details.as_ref())
        .and_then(|details| details.get(BACKGROUND_DETAIL))
        .and_then(Value::as_bool)
        == Some(true);
    let asked = ["run_in_background", "runInBackground", "is_background"]
        .iter()
        .any(|name| arguments.get(*name).and_then(Value::as_bool) == Some(true));
    if flagged || asked {
        Background::Started
    } else {
        Background::No
    }
}

/// Whether `name` is a tool call a driven agent made.
pub fn is_mirrored(name: &str) -> bool {
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn sanitize(text: &str, limit: usize) -> String {
    let cleaned = text
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .take(limit)
        .collect::<String>();
    if cleaned.is_empty() {
        "tool".to_owned()
    } else {
        cleaned
    }
}

/// The id a mirrored call is recorded under: the agent's, made safe for
/// every provider a later model switch may replay the log to. When an external
/// tool ID exceeds 56 characters, append a stable SHA-256 suffix so two long
/// IDs sharing a 56-character prefix never collide in tool correlation.
pub(crate) fn call_id(agent_id: &str) -> String {
    if agent_id.len() <= 56 {
        return format!("ag_{}", sanitize(agent_id, 56));
    }
    let hash = Sha256::digest(agent_id.as_bytes());
    let suffix: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("ag_{}_{suffix}", sanitize(agent_id, 47))
}

/// How a call the agent made is recorded: under the name GoshCoder's own
/// tool of that kind has (after the family prefix), with the argument that
/// tool is read by (`command`, `path`, `pattern`) beside the agent's own. A
/// tool GoshCoder has no counterpart for keeps the agent's name. The
/// transcript, the session log and the advisor then read the call as they
/// read any other.
fn recorded(prefix: &str, start: &ToolStart) -> (String, BTreeMap<String, Value>) {
    let mut arguments = start.arguments.clone();
    let mut set = |key: &str, value: &str| {
        arguments.insert(key.to_owned(), json!(value));
    };
    match &start.activity {
        Activity::Shell { command } => set("command", command),
        Activity::Edit { path } | Activity::Write { path } | Activity::Read { path } => {
            set("path", path);
        }
        Activity::Search { pattern } => set("pattern", pattern),
        Activity::Other => {}
    }
    let name = start
        .activity
        .local_name()
        .map_or_else(|| sanitize(&start.name, 40), str::to_owned);
    (format!("{prefix}{name}"), arguments)
}

/// A mirrored call as GoshCoder's own tool: the name without the family
/// prefix. `None` for a call that is not a driven agent's.
pub fn localized(
    name: &str,
    arguments: &BTreeMap<String, Value>,
) -> Option<(String, BTreeMap<String, Value>)> {
    PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .map(|tool| (tool.to_owned(), arguments.clone()))
}

/// [`localized`] for a recorded tool call.
pub fn local_view(call: &llm::ToolCall) -> Option<llm::ToolCall> {
    localized(&call.name, &call.arguments).map(|(name, arguments)| llm::ToolCall {
        name,
        arguments,
        ..call.clone()
    })
}

/// The first `program` on `PATH`, with the extensions a Windows program may
/// have. An empty `PATH` entry is skipped, not read as the working directory.
pub fn find_on_path(program: &str, lookup: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = lookup("PATH")?;
    // A file with no extension is not a program to Windows; what npm
    // installs beside its `.cmd` under that name is a script for a shell.
    let extensions: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(&path)
        .filter(|directory| !directory.as_os_str().is_empty())
        .flat_map(|directory| {
            extensions
                .iter()
                .map(move |extension| directory.join(format!("{program}{extension}")))
        })
        .find(|candidate| is_program(candidate))
}

fn is_program(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Reads the environment: the catalog's lookup, or the process's.
pub type Lookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The command that starts the agent behind `provider`.
pub fn program(provider: &str) -> &'static str {
    match provider {
        crate::agents_muse::PROVIDER_ID => "muse",
        crate::agents_codex::PROVIDER_ID => "codex",
        crate::agents_claude::PROVIDER_ID => "claude",
        other => protocol_agent(other).map_or("", |profile| profile.program),
    }
}

/// The command a user signs the agent behind `provider` in with.
pub fn sign_in_command(provider: &str) -> String {
    match provider {
        crate::agents_acp::COPILOT_PROVIDER_ID => "copilot login".to_owned(),
        crate::agents_acp::KIRO_PROVIDER_ID => "kiro-cli login".to_owned(),
        crate::agents_acp::KIMI_PROVIDER_ID => "kimi login".to_owned(),
        crate::agents_acp::VIBE_PROVIDER_ID => "vibe --setup".to_owned(),
        crate::agents_acp::OPENCODE_PROVIDER_ID => "opencode auth login".to_owned(),
        crate::agents_acp::GROK_PROVIDER_ID => "grok login".to_owned(),
        crate::agents_acp::DEVIN_PROVIDER_ID => "devin auth login".to_owned(),
        other => program(other).to_owned(),
    }
}

/// The agent behind `provider`, when it is one driven over the Agent Client
/// Protocol.
fn protocol_agent(provider: &str) -> Option<crate::agents_acp::Profile> {
    crate::agents_acp::PROFILES
        .into_iter()
        .find(|profile| profile.provider == provider)
}

/// Where a program is: what the override variable names, else the first on
/// `PATH`, else the first of the `usual` places that holds it.
pub fn find_program(
    program: &str,
    override_name: &str,
    usual: &[PathBuf],
    lookup: &impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    if let Some(explicit) = lookup(override_name).filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(explicit.trim()));
    }
    find_on_path(program, lookup).or_else(|| {
        usual
            .iter()
            .find(|candidate| is_program(candidate))
            .cloned()
    })
}

/// Where the agent behind `provider` is looked for and found.
pub(crate) fn locate(provider: &str, lookup: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    match provider {
        crate::agents_muse::PROVIDER_ID => crate::agents_muse::find_binary(lookup),
        crate::agents_codex::PROVIDER_ID => crate::agents_codex::find_binary(lookup),
        crate::agents_claude::PROVIDER_ID => crate::agents_claude::find_binary(lookup),
        other => protocol_agent(other).and_then(|profile| profile.find(lookup)),
    }
}

/// The variable that says where the agent behind `provider` is.
pub(crate) fn override_variable(provider: &str) -> &'static str {
    match provider {
        crate::agents_muse::PROVIDER_ID => crate::agents_muse::BINARY_ENVIRONMENT,
        crate::agents_codex::PROVIDER_ID => crate::agents_codex::BINARY_ENVIRONMENT,
        crate::agents_claude::PROVIDER_ID => crate::agents_claude::BINARY_ENVIRONMENT,
        other => protocol_agent(other).map_or("", |profile| profile.binary_environment),
    }
}

/// Whether the agent behind `provider` is installed where GoshCoder looks.
/// Asked often (every model list, for every agent), and answering means
/// looking in every directory on `PATH` under every name a program can
/// have, which on Windows is thousands of lookups: the answer is kept for
/// half a minute, which is soon enough to notice an agent just installed.
pub fn installed(provider: &str, lookup: &impl Fn(&str) -> Option<String>) -> bool {
    static KNOWN: OnceLock<Mutex<BTreeMap<String, (Instant, bool)>>> = OnceLock::new();
    let override_name = override_variable(provider);
    if override_name.is_empty() {
        return false;
    }
    // Everything the search reads.
    let key = [
        override_name,
        "PATH",
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
    ]
    .iter()
    .fold(provider.to_owned(), |key, name| {
        format!("{key}\n{}", lookup(name).unwrap_or_default())
    });
    let known = KNOWN.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some((at, found)) = lock(known).get(&key)
        && at.elapsed() < Duration::from_secs(30)
    {
        return *found;
    }
    let found = locate(provider, lookup).is_some_and(|path| is_program(&path));
    let mut known = lock(known);
    // Tests look in many places; a real process in one.
    if known.len() > 64 {
        known.clear();
    }
    known.insert(key, (Instant::now(), found));
    found
}

/// Reads what an agent's tool call does from its name and arguments, for
/// agents whose tools GoshCoder does not know one by one: a command is a
/// shell call, a path with a name that says what is done to it is a read, an
/// edit or a write, a pattern is a search.
pub fn classify(tool: &str, arguments: &BTreeMap<String, Value>) -> Activity {
    let text = |names: &[&str]| {
        names.iter().find_map(|name| {
            arguments
                .get(*name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    };
    let name = tool.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
    let path = text(&[
        "path",
        "file_path",
        "filePath",
        "file",
        "filename",
        "notebook_path",
    ]);
    if has(&["bash", "shell", "exec", "command", "terminal"])
        && let Some(command) = text(&["command", "cmd", "script"])
    {
        return Activity::Shell { command };
    }
    if let Some(path) = path {
        if has(&["edit", "patch", "replace", "update"]) {
            return Activity::Edit { path };
        }
        if has(&["write", "create", "save"]) {
            return Activity::Write { path };
        }
        if has(&["read", "view", "open", "cat"]) {
            return Activity::Read { path };
        }
    }
    if has(&["grep", "search", "glob", "find"])
        && let Some(pattern) = text(&["pattern", "query", "regex", "glob"])
    {
        return Activity::Search { pattern };
    }
    if let Some(command) = text(&["command"]) {
        return Activity::Shell { command };
    }
    Activity::Other
}

/// Appended to a consultation's standing instructions.
pub const READ_ONLY_RULE: &str = "\n\nIn this session you only read and answer. Do not change files, and do not run commands that change anything.";

/// What changed between two texts, as one hunk of a unified diff: the lines
/// both begin with and both end with are left out.
pub fn line_diff(old: &str, new: &str) -> String {
    let old_lines = old.lines().collect::<Vec<_>>();
    let new_lines = new.lines().collect::<Vec<_>>();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    if removed.is_empty() && added.is_empty() {
        return String::new();
    }
    let mut hunk = vec![format!(
        "@@ -{},{} +{},{} @@",
        prefix + 1,
        removed.len(),
        prefix + 1,
        added.len()
    )];
    hunk.extend(removed.iter().map(|line| format!("-{line}")));
    hunk.extend(added.iter().map(|line| format!("+{line}")));
    hunk.join("\n")
}

/// A file as the user would name it: from the workspace when it is in it.
pub fn workspace_path(path: &str, workspace: &Path) -> String {
    let given = Path::new(path);
    if !given.is_absolute() {
        return path.to_owned();
    }
    // The agent may name the directory by another of its names.
    let resolved = fs::canonicalize(workspace).ok();
    [Some(workspace), resolved.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|root| path_under(given, root, cfg!(windows)))
        .map_or_else(
            || path.to_owned(),
            |inside| {
                if inside.as_os_str().is_empty() {
                    ".".to_owned()
                } else {
                    inside.to_string_lossy().into_owned()
                }
            },
        )
}

/// `path` as named from `root`, when it lies under it. Where the file
/// system does not tell `Build` from `build` (`ignore_case`), neither does
/// this: an agent that spells the project's directory in another case is
/// still naming a file of the project.
fn path_under<'a>(path: &'a Path, root: &Path, ignore_case: bool) -> Option<&'a Path> {
    if let Ok(rest) = path.strip_prefix(root) {
        return Some(rest);
    }
    if !ignore_case {
        return None;
    }
    let mut parts = path.components();
    for expected in root.components() {
        let part = parts.next()?;
        if !part.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) {
            return None;
        }
    }
    Some(parts.as_path())
}

/// The first `limit` lines of `text`, and how many more there are.
pub fn clip_lines(text: &str, limit: usize) -> String {
    let total = text.lines().count();
    if total <= limit {
        return text.to_owned();
    }
    let mut clipped = text.lines().take(limit).collect::<Vec<_>>().join("\n");
    clipped.push_str(&format!("\n… {} more lines", total - limit));
    clipped
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut clipped = text
        .chars()
        .take(limit.saturating_sub(1))
        .collect::<String>();
    clipped.push('…');
    clipped
}

fn content_text(content: &[llm::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the user said in one message: the words, and the pictures with
/// them, which stay where they are until they are sent.
struct Said<'a> {
    text: String,
    images: Vec<&'a llm::ImageContent>,
}

/// Every user message, in order.
fn said(context: &llm::Context) -> Vec<Said<'_>> {
    context
        .messages
        .iter()
        .filter_map(|message| match message {
            llm::Message::User(user) => Some(Said {
                text: match &user.content {
                    llm::UserContent::Text(text) => text.clone(),
                    llm::UserContent::Blocks(blocks) => content_text(blocks),
                },
                images: crate::attachments::images_in(&user.content),
            }),
            _ => None,
        })
        .collect()
}

/// The words of some messages, as one.
fn words(said: &[Said<'_>]) -> String {
    said.iter()
        .map(|said| said.text.as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The pictures of some messages, in order.
fn pictures(said: &[Said<'_>]) -> Vec<llm::ImageContent> {
    said.iter()
        .flat_map(|said| said.images.iter().map(|image| (*image).clone()))
        .collect()
}

/// A digest of what was said, by which a conversation is known to begin as
/// it did. A message without pictures counts exactly as it always has, so
/// sessions remembered before pictures were passed on still match. A
/// picture counts by its kind, its length and its two ends: enough to tell
/// one from another without reading megabytes for every request.
fn digest(said: &[Said<'_>]) -> String {
    let mut hasher = Sha256::new();
    for said in said {
        hasher.update((said.text.len() as u64).to_le_bytes());
        hasher.update(said.text.as_bytes());
        for image in &said.images {
            let data = image.data.as_bytes();
            let edge = data.len().min(64);
            hasher.update(b"\0picture\0");
            hasher.update(image.mime_type.as_bytes());
            hasher.update((data.len() as u64).to_le_bytes());
            hasher.update(&data[..edge]);
            hasher.update(&data[data.len() - edge..]);
        }
    }
    hasher
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// How many user messages end the conversation, with no reply after them.
fn trailing_users(context: &llm::Context) -> usize {
    context
        .messages
        .iter()
        .rev()
        .take_while(|message| matches!(message, llm::Message::User(_)))
        .count()
}

/// What was said before the last `new_users` user messages, as plain text:
/// requests and replies, the latest kept when it does not all fit.
fn earlier_conversation(context: &llm::Context, new_users: usize) -> Option<String> {
    let total_users = context
        .messages
        .iter()
        .filter(|message| matches!(message, llm::Message::User(_)))
        .count();
    conversation_between(context, 0, total_users.saturating_sub(new_users))
}

/// The conversation from its `from`th user message up to, and without, its
/// `to`th, as plain text: requests and replies, the latest kept when it
/// does not all fit.
fn conversation_between(context: &llm::Context, from: usize, to: usize) -> Option<String> {
    let keep_users = to;
    let mut seen_users = 0;
    let mut lines = Vec::new();
    for message in &context.messages {
        // Nothing before the first of them: neither the requests nor the
        // replies to them, which whoever is told this gave itself.
        if seen_users <= from && from > 0 && !matches!(message, llm::Message::User(_)) {
            continue;
        }
        match message {
            llm::Message::User(user) => {
                if seen_users >= keep_users {
                    break;
                }
                seen_users += 1;
                if seen_users <= from {
                    continue;
                }
                let text = content_text(&user.content.blocks());
                // A picture from before is said to have been there: only
                // the pictures of the message to act on are sent.
                let shown = match crate::attachments::images_in(&user.content).len() {
                    0 => String::new(),
                    1 => " (with a picture)".to_owned(),
                    count => format!(" (with {count} pictures)"),
                };
                if !text.trim().is_empty() || !shown.is_empty() {
                    lines.push(format!("User{shown}: {}", text.trim()));
                }
            }
            llm::Message::Assistant(assistant) => {
                let text = content_text(&assistant.content);
                if !text.trim().is_empty() {
                    lines.push(format!("Assistant: {}", text.trim()));
                }
            }
            llm::Message::ToolResult(_) => {}
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for line in lines.iter().rev() {
        let length = line.chars().count();
        if used + length > PREAMBLE_BUDGET && !kept.is_empty() {
            kept.push("(earlier messages left out)".to_owned());
            break;
        }
        used += length;
        kept.push(clip(line, PREAMBLE_BUDGET));
    }
    kept.reverse();
    Some(kept.join("\n\n"))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The reasoning levels a driven agent takes, as a model's thinking map:
/// GoshCoder's levels pass through under their own names.
pub fn thinking_levels(levels: &[&str]) -> llm::ThinkingLevelMap {
    let mut map = llm::ThinkingLevelMap::new();
    for level in [
        llm::THINKING_OFF,
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        llm::THINKING_MAX,
    ] {
        map.insert(
            level.to_owned(),
            levels.contains(&level).then(|| level.to_owned()),
        );
    }
    map
}

#[cfg(test)]
pub mod test_support {
    //! A driver that plays a script, for tests here and of what is built on
    //! the bridge.

    use super::*;
    use std::sync::mpsc::Sender;

    /// What a scripted agent was asked to do, as its driver saw it.
    #[derive(Default)]
    pub struct Board {
        pub opened: Mutex<Vec<Spec>>,
        pub sent: Mutex<Vec<String>>,
        pub replies: Mutex<Vec<(String, Reply)>>,
        pub steered: Mutex<Vec<String>>,
        /// What open sessions were told they may do without asking.
        pub switched: Mutex<Vec<Permissions>>,
        /// The names of the MCP servers that went with each of those.
        pub switched_servers: Mutex<Vec<Vec<String>>>,
        /// The reasoning level each message was sent with.
        pub efforts: Mutex<Vec<String>>,
        /// The pictures each message was sent with, by their base64.
        pub pictures: Mutex<Vec<Vec<String>>>,
        /// What the agent was told to keep, each time it was asked to
        /// compact its context.
        pub compacted: Mutex<Vec<String>>,
        pub interrupts: Mutex<usize>,
        pub closed: Mutex<usize>,
        /// How calls the agent left running ended, as it reports that with
        /// no turn open: a test puts one here when the command "ends".
        pub ended: Mutex<Vec<ToolEnd>>,
        changed: Condvar,
    }

    impl BackgroundEnds for Board {
        fn take(&self) -> Vec<ToolEnd> {
            std::mem::take(&mut lock(&self.ended))
        }
    }

    impl Board {
        /// Waits for the reply to the ask with this id.
        pub fn reply_to(&self, ask: &str) -> Reply {
            let mut replies = lock(&self.replies);
            loop {
                if let Some((_, reply)) = replies.iter().find(|(id, _)| id == ask) {
                    return reply.clone();
                }
                replies = self
                    .changed
                    .wait_timeout(replies, TICK)
                    .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
            }
        }

        /// Waits until the turn has been interrupted.
        pub fn interrupted(&self) {
            let mut interrupts = lock(&self.interrupts);
            while *interrupts == 0 {
                interrupts = self
                    .changed
                    .wait_timeout(interrupts, TICK)
                    .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
            }
        }
    }

    /// Plays one turn: given the message, sends events and may wait on the
    /// board. Returning without [`Event::Finished`] is a lost agent.
    pub type Play = Arc<dyn Fn(&str, &Sender<Event>, &Arc<Board>) + Send + Sync>;

    pub struct ScriptedDriver {
        pub board: Arc<Board>,
        pub play: Play,
        /// Refuse to continue an earlier session, as an agent that forgot it.
        pub forgets: bool,
        /// Take a new message only when a turn is over.
        pub waits: bool,
        /// Open an earlier session when asked, then fail its first message
        /// as a session that is not there.
        pub loses: bool,
        /// Change what a session may do without asking in place.
        pub switches: bool,
        /// Compact a session's context when asked.
        pub compacts: bool,
        /// Take pictures with a message.
        pub sees: bool,
        /// Have no way of its own to be held to reading.
        pub unheld: bool,
        /// Take the user's MCP servers with a session.
        pub takes: bool,
        /// Of the servers it is given, the ones it says it could not take.
        pub leaves_out: Vec<String>,
        /// Report how a call it left running ended.
        pub confirms: bool,
    }

    impl ScriptedDriver {
        pub fn new(play: Play) -> Self {
            Self {
                board: Arc::new(Board::default()),
                play,
                forgets: false,
                waits: false,
                loses: false,
                switches: false,
                compacts: false,
                sees: false,
                unheld: false,
                takes: false,
                leaves_out: Vec::new(),
                confirms: false,
            }
        }
    }

    struct ScriptedSession {
        id: String,
        board: Arc<Board>,
        play: Play,
        waits: bool,
        lost: bool,
        switches: bool,
        compacts: bool,
        sees: bool,
        unheld: bool,
        left_out: Vec<String>,
        /// The pictures to go with the message being sent.
        attached: Vec<String>,
        confirms: bool,
    }

    struct ScriptedControl(Arc<Board>, bool);

    impl Control for ScriptedControl {
        fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure> {
            lock(&self.0.replies).push((ask.id.clone(), reply.clone()));
            self.0.changed.notify_all();
            Ok(())
        }

        fn interrupt(&self) -> Result<(), Failure> {
            *lock(&self.0.interrupts) += 1;
            self.0.changed.notify_all();
            Ok(())
        }

        fn steer(&self, text: &str) -> Result<(), Failure> {
            if self.1 {
                return Err(Failure::new(FailureKind::Later, "one message at a time"));
            }
            lock(&self.0.steered).push(text.to_owned());
            Ok(())
        }
    }

    impl Session for ScriptedSession {
        fn id(&self) -> String {
            self.id.clone()
        }

        fn send(&mut self, text: &str, effort: &str) -> Result<Running, Failure> {
            if self.lost {
                return Err(Failure::new(FailureKind::NoSession, "no such session"));
            }
            lock(&self.board.sent).push(text.to_owned());
            lock(&self.board.efforts).push(effort.to_owned());
            lock(&self.board.pictures).push(std::mem::take(&mut self.attached));
            let (sender, events) = std::sync::mpsc::channel();
            let play = Arc::clone(&self.play);
            let board = Arc::clone(&self.board);
            let text = text.to_owned();
            thread::spawn(move || play(&text, &sender, &board));
            Ok(Running {
                events,
                control: Arc::new(ScriptedControl(Arc::clone(&self.board), self.waits)),
            })
        }

        fn takes_images(&self) -> bool {
            self.sees
        }

        fn holds_to_reading(&self) -> bool {
            !self.unheld
        }

        fn send_with(
            &mut self,
            text: &str,
            images: &[llm::ImageContent],
            effort: &str,
        ) -> Result<Running, Failure> {
            self.attached = images.iter().map(|image| image.data.clone()).collect();
            self.send(text, effort)
        }

        fn set_permissions(&mut self, permissions: Permissions) -> Result<bool, Failure> {
            self.set_permissions_with(permissions, &[])
        }

        fn set_permissions_with(
            &mut self,
            permissions: Permissions,
            servers: &[McpServer],
        ) -> Result<bool, Failure> {
            if self.switches {
                lock(&self.board.switched).push(permissions);
                lock(&self.board.switched_servers)
                    .push(servers.iter().map(|server| server.name.clone()).collect());
            }
            Ok(self.switches)
        }

        fn mcp_left_out(&self) -> Vec<String> {
            self.left_out.clone()
        }

        fn compact(&mut self, instructions: &str) -> Result<Option<Running>, Failure> {
            if !self.compacts {
                return Ok(None);
            }
            lock(&self.board.compacted).push(instructions.to_owned());
            let (sender, events) = std::sync::mpsc::channel();
            let _ = sender.send(Event::Notice(
                "The scripted agent compacted its context, which held 90,000 tokens.".to_owned(),
            ));
            let _ = sender.send(done());
            Ok(Some(Running {
                events,
                control: Arc::new(ScriptedControl(Arc::clone(&self.board), self.waits)),
            }))
        }

        fn background(&self) -> Option<Arc<dyn BackgroundEnds>> {
            self.confirms
                .then(|| Arc::clone(&self.board) as Arc<dyn BackgroundEnds>)
        }

        fn close(&mut self) {
            *lock(&self.board.closed) += 1;
        }
    }

    impl Driver for ScriptedDriver {
        fn provider(&self) -> &'static str {
            crate::agents_muse::PROVIDER_ID
        }

        fn prefix(&self) -> &'static str {
            crate::agents_muse::PREFIX
        }

        fn name(&self) -> &'static str {
            "the scripted agent"
        }

        fn takes_mcp_servers(&self) -> bool {
            self.takes
        }

        fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
            if self.forgets && spec.resume.is_some() {
                return Err(Failure::other("no such session"));
            }
            let mut opened = lock(&self.board.opened);
            opened.push(spec.clone());
            Ok(Box::new(ScriptedSession {
                id: spec
                    .resume
                    .clone()
                    .unwrap_or_else(|| format!("agent-session-{}", opened.len())),
                board: Arc::clone(&self.board),
                play: Arc::clone(&self.play),
                waits: self.waits,
                lost: self.loses && spec.resume.is_some(),
                switches: self.switches,
                compacts: self.compacts,
                sees: self.sees,
                unheld: self.unheld,
                // Said only of a session that was given servers at all.
                left_out: if spec.mcp_servers.is_empty() {
                    Vec::new()
                } else {
                    self.leaves_out.clone()
                },
                attached: Vec::new(),
                confirms: self.confirms,
            }))
        }
    }

    /// An MCP server of the user's, whose `env` holds something secret.
    pub fn mcp_server(name: &str) -> McpServer {
        McpServer {
            name: name.to_owned(),
            transport: crate::mcp_config::Transport::Stdio {
                command: "npx".to_owned(),
                args: vec!["-y".to_owned(), format!("{name}-server")],
                env: BTreeMap::from([("API_KEY".to_owned(), "s3cret-value".to_owned())]),
                cwd: None,
            },
            start_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_secs(120),
        }
    }

    /// What a request wrote, in order.
    #[derive(Clone, Debug, PartialEq)]
    pub enum Wrote {
        Text(String),
        Thinking(String),
        Tool {
            id: String,
            name: String,
            arguments: BTreeMap<String, Value>,
        },
    }

    #[derive(Default)]
    pub struct Collected {
        pub wrote: Vec<Wrote>,
        pub usage: llm::Usage,
    }

    impl Collected {
        pub fn text(&self) -> String {
            self.wrote
                .iter()
                .filter_map(|wrote| match wrote {
                    Wrote::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        }

        pub fn tools(&self) -> Vec<(String, String)> {
            self.wrote
                .iter()
                .filter_map(|wrote| match wrote {
                    Wrote::Tool { id, name, .. } => Some((id.clone(), name.clone())),
                    _ => None,
                })
                .collect()
        }
    }

    impl Sink for Collected {
        fn text(&mut self, delta: &str) -> Result<(), String> {
            match self.wrote.last_mut() {
                Some(Wrote::Text(text)) => text.push_str(delta),
                _ => self.wrote.push(Wrote::Text(delta.to_owned())),
            }
            Ok(())
        }

        fn thinking(&mut self, delta: &str) -> Result<(), String> {
            match self.wrote.last_mut() {
                Some(Wrote::Thinking(text)) => text.push_str(delta),
                _ => self.wrote.push(Wrote::Thinking(delta.to_owned())),
            }
            Ok(())
        }

        fn tool(
            &mut self,
            id: &str,
            name: &str,
            arguments: BTreeMap<String, Value>,
        ) -> Result<(), String> {
            self.wrote.push(Wrote::Tool {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            });
            Ok(())
        }

        fn usage(&mut self, usage: llm::Usage) {
            self.usage = usage;
        }
    }

    pub fn model(id: &str) -> llm::Model {
        llm::Model {
            id: id.to_owned(),
            name: id.to_owned(),
            api: API.to_owned(),
            provider: crate::agents_muse::PROVIDER_ID.to_owned(),
            ..llm::Model::default()
        }
    }

    pub fn user(text: &str) -> llm::Message {
        llm::Message::User(llm::UserMessage::text(text, 0))
    }

    pub fn reply(text: &str) -> llm::Message {
        llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![llm::ContentBlock::text(text)],
            ..llm::AssistantMessage::default()
        }))
    }

    /// A context that has tools, which is what makes a request the work
    /// itself rather than a consultation.
    pub fn coding(messages: Vec<llm::Message>) -> llm::Context {
        llm::Context {
            system_prompt: "You are GoshCoder.".to_owned(),
            messages,
            tools: vec![llm::Tool {
                name: "bash".to_owned(),
                description: String::new(),
                parameters: json!({"type": "object"}),
                constrained_sampling: None,
            }],
        }
    }

    pub fn options(session: &str) -> agent::RequestOptions {
        agent::RequestOptions {
            cancellation: agent::CancellationToken::default(),
            thinking_level: "high".to_owned(),
            thinking_budgets: None,
            temperature: None,
            max_tokens: None,
            tool_choice: None,
            cache_retention: None,
            session_id: session.to_owned(),
            assistant_event_listener: None,
            required_auth: None,
            has_steering: None,
        }
    }

    pub fn shell(id: &str, command: &str) -> ToolStart {
        ToolStart {
            id: id.to_owned(),
            name: "shell".to_owned(),
            arguments: BTreeMap::from([("command".to_owned(), json!(command))]),
            activity: Activity::Shell {
                command: command.to_owned(),
            },
            label: String::new(),
        }
    }

    /// One request of a coding agent's model, served by `bridge` and turned
    /// into the assistant message the provider layer makes of it: the reply
    /// so far, up to the agent's next call or its turn's end.
    pub fn respond(
        bridge: &Bridge,
        model: &llm::Model,
        context: &llm::Context,
        options: &agent::RequestOptions,
    ) -> llm::AssistantMessage {
        let mut collected = Collected::default();
        let step = bridge.run(model, context, options, &mut collected);
        let failed = |problem: &str| {
            llm::AssistantMessage::error(
                model.api.clone(),
                model.provider.clone(),
                model.id.clone(),
                problem.to_owned(),
                0,
            )
        };
        let mut message = llm::AssistantMessage {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            stop_reason: crate::stream::STOP_STOP.to_owned(),
            usage: collected.usage.clone(),
            content: collected
                .wrote
                .iter()
                .filter_map(|wrote| match wrote {
                    Wrote::Text(text) => Some(llm::ContentBlock::text(text.clone())),
                    Wrote::Thinking(_) => None,
                    Wrote::Tool {
                        id,
                        name,
                        arguments,
                    } => Some(llm::ContentBlock::ToolCall(llm::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        thought_signature: String::new(),
                        namespace: String::new(),
                    })),
                })
                .collect(),
            ..llm::AssistantMessage::default()
        };
        match step {
            Ok(Step::Tools) => message.stop_reason = crate::stream::STOP_TOOL_USE.to_owned(),
            Ok(Step::Done) => {}
            Err(Stop::Cancelled) => {
                message = failed("Request was aborted");
                message.stop_reason = crate::stream::STOP_ABORTED.to_owned();
            }
            Err(Stop::Failed(problem)) => message = failed(&problem),
        }
        message
    }

    pub fn done() -> Event {
        Event::Finished(Finish {
            outcome: Outcome::Completed,
            usage: llm::Usage {
                input: 10,
                output: 5,
                total_tokens: 15,
                ..llm::Usage::default()
            },
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_project_file_is_named_from_the_project_whatever_the_case_of_its_directory() {
        let root = Path::new("/Work/GoshDOS");
        // As it is spelt, and where the file system does not tell cases
        // apart, as the agent spelt it.
        assert_eq!(
            path_under(Path::new("/Work/GoshDOS/scripts/sanitize.py"), root, false),
            Some(Path::new("scripts/sanitize.py"))
        );
        assert_eq!(
            path_under(Path::new("/work/goshdos/scripts/sanitize.py"), root, false),
            None
        );
        assert_eq!(
            path_under(Path::new("/work/goshdos/scripts/sanitize.py"), root, true),
            Some(Path::new("scripts/sanitize.py"))
        );
        // Another directory is another directory in any case.
        assert_eq!(
            path_under(
                Path::new("/work/goshdos-old/scripts/sanitize.py"),
                root,
                true
            ),
            None
        );
        assert_eq!(path_under(Path::new("/work"), root, true), None);
    }

    use super::test_support::*;
    use super::*;

    fn bridge(driver: ScriptedDriver) -> (Arc<Bridge>, Arc<Board>) {
        let board = Arc::clone(&driver.board);
        let mut bridge = Bridge::new(vec![Arc::new(driver)]);
        bridge.interrupt_grace = Duration::from_millis(150);
        (Arc::new(bridge), board)
    }

    fn run(
        bridge: &Bridge,
        context: &llm::Context,
        options: &agent::RequestOptions,
    ) -> (Result<Step, Stop>, Collected) {
        let mut collected = Collected::default();
        let step = bridge.run(&model("default"), context, options, &mut collected);
        (step, collected)
    }

    fn no_update() -> agent::ToolUpdate {
        Arc::new(|_| {})
    }

    fn write_ask(id: &str, tool: &str) -> Ask {
        Ask {
            id: id.to_owned(),
            tool: Some(tool.to_owned()),
            title: "Change this file?".to_owned(),
            detail: "hello.txt".to_owned(),
            kind: AskKind::Approval(vec![
                Choice {
                    id: "allow".to_owned(),
                    label: "Allow once".to_owned(),
                    allows: true,
                    ..Choice::default()
                },
                Choice {
                    id: "reject".to_owned(),
                    label: "Reject".to_owned(),
                    allows: false,
                    takes_feedback: true,
                    ..Choice::default()
                },
            ]),
            token: json!({}),
        }
    }

    /// An edit that asks first, and does what it was told.
    fn asking_play() -> Play {
        Arc::new(|_, events, board| {
            let start = ToolStart {
                id: "w1".to_owned(),
                name: "write_file".to_owned(),
                arguments: BTreeMap::from([("path".to_owned(), json!("hello.txt"))]),
                activity: Activity::Write {
                    path: "hello.txt".to_owned(),
                },
                label: String::new(),
            };
            let _ = events.send(Event::ToolStarted(start));
            let _ = events.send(Event::Asked(write_ask("a1", "w1")));
            let (output, is_error) = match board.reply_to("a1") {
                Reply::Choice { id, .. } if id == "allow" => ("Wrote hello.txt".to_owned(), false),
                Reply::Choice { feedback, .. } => (format!("Declined. {feedback}"), true),
                other => (format!("{other:?}"), true),
            };
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "w1".to_owned(),
                output,
                is_error,
                diff: String::new(),
                background: false,
            }));
            let _ = events.send(Event::Text("Finished.".to_owned()));
            let _ = events.send(done());
        })
    }

    #[test]
    fn a_turn_comes_back_in_order_a_tool_call_at_a_time() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Thinking("Checking the files.".to_owned()));
            let _ = events.send(Event::Text("I'll look.".to_owned()));
            let _ = events.send(Event::ToolStarted(shell("t1", "ls")));
            let _ = events.send(Event::ToolOutput {
                id: "t1".to_owned(),
                delta: "a.txt".to_owned(),
            });
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "t1".to_owned(),
                output: "a.txt\nb.txt".to_owned(),
                ..ToolEnd::default()
            }));
            // Said after the call: it must not be shown before it.
            let _ = events.send(Event::Text("Two files.".to_owned()));
            let _ = events.send(done());
        })));
        let context = coding(vec![user("what is here?")]);
        let options = options("s1");

        let (step, first) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Tools));
        assert_eq!(
            first.wrote[..2],
            [
                Wrote::Thinking("Checking the files.".to_owned()),
                Wrote::Text("I'll look.".to_owned())
            ]
        );
        // Recorded as GoshCoder's own tool of that kind, under the family
        // prefix that keeps it from ever running one.
        let tools = first.tools();
        assert_eq!(tools, [("ag_t1".to_owned(), "muse_bash".to_owned())]);
        assert!(is_mirrored(&tools[0].1));
        assert_eq!(
            localized("muse_bash", &BTreeMap::new()).map(|(name, _)| name),
            Some("bash".to_owned())
        );
        assert_eq!(localized("bash", &BTreeMap::new()), None);

        // "Running" the call is waiting for the agent's own run of it.
        let result = bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect("the agent's result");
        assert_eq!(result.content[0].plain_text(), Some("a.txt\nb.txt"));

        let (step, second) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(second.wrote, [Wrote::Text("Two files.".to_owned())]);
        assert_eq!(second.usage.total_tokens, 15);

        // One agent session, one message, nothing of GoshCoder's own prompt.
        assert_eq!(*lock(&board.sent), ["what is here?"]);
        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].role, Role::Coding);
        assert!(opened[0].instructions.is_empty());
        assert_eq!(
            opened[0].model_choice(),
            None,
            "default leaves it to the agent"
        );
    }

    #[test]
    fn files_are_named_from_the_workspace_and_a_message_begins_with_its_first_line() {
        let workspace = std::env::temp_dir().join("goshcoder-agents-workspace");
        let inside = workspace.join("src").join("a.rs");
        let play_path = inside.to_string_lossy().into_owned();
        let (bridge, _) = bridge(ScriptedDriver::new(Arc::new(move |_, events, _| {
            let _ = events.send(Event::Text("Fixing it.".to_owned()));
            let _ = events.send(Event::ToolStarted(ToolStart {
                id: "t1".to_owned(),
                name: "Edit".to_owned(),
                arguments: BTreeMap::from([("file_path".to_owned(), json!(play_path))]),
                activity: Activity::Edit {
                    path: play_path.clone(),
                },
                label: String::new(),
            }));
            let _ = events.send(Event::ToolStarted(ToolStart {
                id: "t2".to_owned(),
                name: "Read".to_owned(),
                activity: Activity::Read {
                    path: "/etc/hosts".to_owned(),
                },
                ..ToolStart::default()
            }));
            for id in ["t1", "t2"] {
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: id.to_owned(),
                    ..ToolEnd::default()
                }));
            }
            // The agent's own messages are apart by a blank line.
            let _ = events.send(Event::Text("\n\nFixed.".to_owned()));
            let _ = events.send(Event::Text("\n\nAnything else?".to_owned()));
            let _ = events.send(done());
        })));
        bridge.set_workspace(Some(workspace));
        let context = coding(vec![user("fix it")]);
        let options = options("s1");

        // The two calls arrive together or one after the other.
        let mut paths = Vec::new();
        let last = loop {
            let (step, wrote) = run(&bridge, &context, &options);
            if step == Ok(Step::Done) {
                break wrote;
            }
            assert_eq!(step, Ok(Step::Tools));
            for item in &wrote.wrote {
                if let Wrote::Tool { id, arguments, .. } = item {
                    paths.extend(arguments.get("path").cloned());
                    bridge
                        .await_call(id, &options.cancellation, &no_update())
                        .expect("the agent's result");
                }
            }
        };
        // In the workspace: named from it. Elsewhere: as the agent named it.
        let relative = Path::new("src").join("a.rs").to_string_lossy().into_owned();
        assert_eq!(paths, [json!(relative), json!("/etc/hosts")]);
        let second = last;
        // What follows a tool call is a message of its own here, and starts
        // with its text; what is between its paragraphs stays.
        assert_eq!(
            second.wrote,
            [Wrote::Text("Fixed.\n\nAnything else?".to_owned())]
        );
    }

    #[test]
    fn what_the_agent_asks_is_put_to_the_user_and_their_answer_given() {
        let (bridge, board) = bridge(ScriptedDriver::new(asking_play()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        bridge.set_asker(Some(Arc::new(move |ask, _| {
            lock(&seen).push(ask.title.clone());
            Reply::Choice {
                id: "allow".to_owned(),
                feedback: String::new(),
            }
        })));
        let context = coding(vec![user("write it")]);
        let options = options("s1");
        let (step, first) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Tools));
        assert_eq!(first.tools()[0].1, "muse_write");
        let result = bridge
            .await_call("ag_w1", &options.cancellation, &no_update())
            .expect("allowed");
        assert_eq!(result.content[0].plain_text(), Some("Wrote hello.txt"));
        assert_eq!(*lock(&asked), ["Change this file?"]);
        assert_eq!(lock(&board.replies).len(), 1);
        let (step, rest) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(rest.text(), "Finished.");
    }

    #[test]
    fn with_nobody_to_ask_the_answer_is_no_and_nothing_waits() {
        let (bridge, board) = bridge(ScriptedDriver::new(asking_play()));
        let context = coding(vec![user("write it")]);
        let options = options("s1");
        let (step, _) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Tools));
        let refused = bridge
            .await_call("ag_w1", &options.cancellation, &no_update())
            .expect_err("declined");
        assert!(refused.contains("non-interactive"), "{refused}");
        assert!(matches!(
            &lock(&board.replies)[0].1,
            Reply::Choice { id, feedback } if id == "reject" && feedback.contains("Nobody")
        ));
        // The record says what happened, without the agent's name.
        let (step, rest) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        let text = rest.text();
        assert!(text.contains("nobody is here to give one"), "{text}");
        assert!(text.ends_with("Finished."), "{text}");
    }

    #[test]
    fn a_request_without_tools_is_a_separate_read_only_consultation() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, board| {
            if text.contains("review") {
                // Even a consultation's agent may try; it is told no.
                let _ = events.send(Event::Asked(write_ask("a1", "w1")));
                let reply = board.reply_to("a1");
                let _ = events.send(Event::Text(format!("{reply:?}")));
            } else {
                let _ = events.send(Event::Text("Working.".to_owned()));
            }
            let _ = events.send(done());
        })));
        // Somebody is there, and still must not be asked.
        bridge.set_asker(Some(Arc::new(|_, _| panic!("a consultation asks nobody"))));

        let work = coding(vec![user("do the work")]);
        assert_eq!(run(&bridge, &work, &options("s1")).0, Ok(Step::Done));

        let consultation = llm::Context {
            system_prompt: "You are an independent reviewer.".to_owned(),
            messages: vec![user("review this plan")],
            tools: Vec::new(),
        };
        let (step, advice) = run(&bridge, &consultation, &options("s1"));
        assert_eq!(step, Ok(Step::Done));
        assert!(advice.text().contains("reject"), "{}", advice.text());

        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 2, "its own session, not the coding one");
        assert_eq!(opened[1].role, Role::Consult);
        assert_eq!(opened[1].instructions, "You are an independent reviewer.");
        // A second consultation is not a continuation of the first.
        drop(opened);
        let another = llm::Context {
            messages: vec![user("another matter")],
            ..consultation
        };
        assert_eq!(run(&bridge, &another, &options("s1")).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 3);
        assert_eq!(*lock(&board.closed), 1, "the first consultation's session");
    }

    #[test]
    fn a_conversation_stays_in_one_agent_session_until_it_diverges() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        })));
        let options = options("s1");
        let first = coding(vec![user("one")]);
        assert_eq!(run(&bridge, &first, &options).0, Ok(Step::Done));
        let second = coding(vec![user("one"), reply("re: one"), user("two")]);
        assert_eq!(run(&bridge, &second, &options).0, Ok(Step::Done));
        // Only what is new is sent; the agent has the rest.
        assert_eq!(*lock(&board.sent), ["one", "two"]);
        assert_eq!(lock(&board.opened).len(), 1);

        // A run continued with nothing new to say.
        assert_eq!(run(&bridge, &second, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.sent)[2], "Continue.");

        // A branch: the conversation no longer begins as the agent knows it.
        // A new session is told what was said, and given the new message.
        let branch = coding(vec![user("uno"), reply("re: uno"), user("dos")]);
        assert_eq!(run(&bridge, &branch, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 2);
        let sent = lock(&board.sent);
        let joined = &sent[3];
        assert!(joined.contains("already under way"), "{joined}");
        assert!(joined.contains("User: uno"), "{joined}");
        assert!(joined.contains("Assistant: re: uno"), "{joined}");
        assert!(joined.ends_with("dos"), "{joined}");
        drop(sent);

        // Another model of the same agent continues the same session.
        let mut collected = Collected::default();
        let third = coding(vec![
            user("uno"),
            reply("re: uno"),
            user("dos"),
            user("tres"),
        ]);
        let step = bridge.run(&model("other-model"), &third, &options, &mut collected);
        assert_eq!(step, Ok(Step::Done));
        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 3);
        assert_eq!(opened[2].resume.as_deref(), Some("agent-session-2"));
        assert_eq!(opened[2].model_choice(), Some("other-model"));
        assert_eq!(lock(&board.sent)[4], "tres");
    }

    /// The agent works from its own record of the conversation, so it is
    /// the agent that compacts it: asked to, where it can be asked, and
    /// with the conversation going on in the same session afterwards.
    #[test]
    fn the_agents_context_is_the_agents_to_compact() {
        let play: Play = Arc::new(|text, events, _| {
            // How large its context is, as an agent says in passing.
            let _ = events.send(Event::Window(1_000_000));
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let mut driver = ScriptedDriver::new(Arc::clone(&play));
        driver.compacts = true;
        let (bridge, board) = bridge(driver);
        let provider = crate::agents_muse::PROVIDER_ID;
        let never = || false;

        // Nothing of the agent's exists before the first message.
        let early = bridge
            .compact(provider, "s1", "", &never)
            .expect_err("no session");
        assert!(early.contains("no session open"), "{early}");
        assert_eq!(bridge.window(provider, "default"), None);

        let mut options = options("s1");
        let first = coding(vec![user("one")]);
        assert_eq!(run(&bridge, &first, &options).0, Ok(Step::Done));
        // What the agent said of its context is what GoshCoder goes by.
        assert_eq!(bridge.window(provider, "default"), Some(1_000_000));
        assert_eq!(bridge.window(provider, "another"), None);

        let told = bridge.compact(provider, "s1", "", &never).expect("asked");
        assert_eq!(
            told,
            "The scripted agent compacted its context, which held 90,000 tokens."
        );
        // What to keep is passed on, and said to be lost on an agent that
        // takes none.
        let told = bridge
            .compact(provider, "s1", "  keep the test names ", &never)
            .expect("asked");
        assert!(told.ends_with("so yours were not used."), "{told}");
        assert_eq!(*lock(&board.compacted), ["", "keep the test names"]);
        // Another conversation's agent session is not this one's.
        assert!(bridge.compact(provider, "s2", "", &never).is_err());

        // The conversation goes on where it was, and each message carries
        // the reasoning level asked for: the agent's own when it is off.
        options.thinking_level = llm::THINKING_OFF.to_owned();
        let second = coding(vec![user("one"), reply("re: one"), user("two")]);
        assert_eq!(run(&bridge, &second, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 1);
        assert_eq!(*lock(&board.sent), ["one", "two"]);
        assert_eq!(*lock(&board.efforts), ["high", ""]);

        // An agent that cannot be asked says so, and nothing is changed.
        let silent = ScriptedDriver::new(play);
        let silent_board = Arc::clone(&silent.board);
        let silent = Bridge::new(vec![Arc::new(silent)]);
        assert_eq!(run(&silent, &first, &options).0, Ok(Step::Done));
        let told = silent
            .compact(provider, "s1", "", &never)
            .expect("answered");
        assert!(told.contains("cannot be asked to"), "{told}");
        assert!(lock(&silent_board.compacted).is_empty());
    }

    /// A plan is made read-only. An agent with no way of its own to be held
    /// to that is told to change nothing, and the user is told, once, that
    /// this is all that holds it. A consultation's answer is left as the
    /// agent gave it.
    #[test]
    fn an_agent_nothing_holds_to_reading_is_said_to_be_when_it_plans() {
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {}", text.len())));
            let _ = events.send(done());
        });
        let mut driver = ScriptedDriver::new(Arc::clone(&play));
        driver.unheld = true;
        driver.switches = true;
        let (bridge, _) = bridge(driver);
        let options = options("s1");
        let warning = "has no read-only mode over this interface";

        let first = planning(vec![user("plan the importer")]);
        let (step, wrote) = run(&bridge, &first, &options);
        assert_eq!(step, Ok(Step::Done));
        assert!(wrote.text().contains(warning), "{}", wrote.text());
        // Said once for the plan, not with every message of it.
        let second = planning(vec![
            user("plan the importer"),
            reply("a plan"),
            user("and the tests?"),
        ]);
        let (_, wrote) = run(&bridge, &second, &options);
        assert!(!wrote.text().contains(warning), "{}", wrote.text());
        // Work that may change things has nothing to be warned of.
        let third = coding(vec![
            user("plan the importer"),
            reply("a plan"),
            user("and the tests?"),
            reply("those too"),
            user("go"),
        ]);
        let (_, wrote) = run(&bridge, &third, &options);
        assert!(!wrote.text().contains(warning), "{}", wrote.text());

        // A consultation's reply is the advisor's to read: nothing is put
        // in it.
        let consult = llm::Context {
            system_prompt: "You review plans.".to_owned(),
            messages: vec![user("is this plan sound?")],
            tools: Vec::new(),
        };
        let (_, wrote) = run(&bridge, &consult, &options);
        assert!(!wrote.text().contains(warning), "{}", wrote.text());

        // An agent that holds itself to reading is not spoken for.
        let mut held = ScriptedDriver::new(play);
        held.switches = true;
        let held = Bridge::new(vec![Arc::new(held)]);
        let (_, wrote) = run(&held, &first, &options);
        assert!(!wrote.text().contains(warning), "{}", wrote.text());
    }

    /// Pictures the user attached go to the agent with the message they
    /// came with, in whatever form its interface has. An agent with no form
    /// for them is told there were some, and so is the user.
    #[test]
    fn pictures_go_with_their_message_to_an_agent_that_takes_them() {
        let picture = |data: &str| llm::ImageContent {
            data: data.to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let shown = |text: &str, data: &[&str]| {
            crate::attachments::user_message(
                text,
                data.iter().map(|data| picture(data)).collect(),
                0,
            )
        };
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let mut driver = ScriptedDriver::new(Arc::clone(&play));
        driver.sees = true;
        let (bridge, board) = bridge(driver);
        let options = options("s1");

        let first = coding(vec![shown("what is this?", &["AAAA", "BBBB"])]);
        assert_eq!(run(&bridge, &first, &options).0, Ok(Step::Done));
        assert_eq!(*lock(&board.sent), ["what is this?"]);
        assert_eq!(*lock(&board.pictures), [vec!["AAAA", "BBBB"]]);

        // The next message has none, and the first one's are not sent again.
        let second = coding(vec![
            shown("what is this?", &["AAAA", "BBBB"]),
            reply("re: what is this?"),
            user("and in words?"),
        ]);
        assert_eq!(run(&bridge, &second, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.pictures)[1], Vec::<String>::new());
        assert_eq!(lock(&board.opened).len(), 1);

        // A picture with nothing said is still a message.
        let third = coding(vec![
            shown("what is this?", &["AAAA", "BBBB"]),
            reply("re: what is this?"),
            user("and in words?"),
            reply("re: and in words?"),
            shown("", &["CCCC"]),
        ]);
        assert_eq!(run(&bridge, &third, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.sent)[2], "");
        assert_eq!(lock(&board.pictures)[2], ["CCCC"]);

        // The same words with another picture are another conversation: the
        // agent starts over, told what was said and that a picture was
        // there, and sent the pictures of the message to act on.
        let other = coding(vec![
            shown("what is this?", &["ZZZZ"]),
            reply("a cat"),
            shown("and this?", &["YYYY"]),
        ]);
        assert_eq!(run(&bridge, &other, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 2);
        let joined = lock(&board.sent)[3].clone();
        assert!(
            joined.contains("User (with a picture): what is this?"),
            "{joined}"
        );
        assert!(joined.ends_with("and this?"), "{joined}");
        assert_eq!(lock(&board.pictures)[3], ["YYYY"]);

        // An agent with no form for pictures: said to it, and to the user.
        let blind = ScriptedDriver::new(play);
        let blind_board = Arc::clone(&blind.board);
        let blind = Bridge::new(vec![Arc::new(blind)]);
        let (step, wrote) = run(&blind, &first, &options);
        assert_eq!(step, Ok(Step::Done));
        let sent = lock(&blind_board.sent)[0].clone();
        assert!(sent.starts_with("what is this?"), "{sent}");
        assert!(
            sent.contains("attached 2 pictures to this message, which could not be passed on"),
            "{sent}"
        );
        assert!(lock(&blind_board.pictures)[0].is_empty());
        let said = wrote.text();
        assert!(
            said.contains("takes no pictures over this interface, so the 2 pictures with this message were not passed on"),
            "{said}"
        );
    }

    /// A message with pictures that arrives while the agent is working is
    /// not squeezed into the running turn as words: it waits, and is sent
    /// whole when the turn is over.
    #[test]
    fn a_message_with_pictures_added_mid_turn_is_sent_whole_afterwards() {
        let mut driver = ScriptedDriver::new(Arc::new(|text, events, _| {
            if text == "start" {
                let _ = events.send(Event::ToolStarted(shell("t1", "make")));
                // Still at work when the next message comes.
                thread::sleep(Duration::from_millis(300));
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: "t1".to_owned(),
                    output: "ok".to_owned(),
                    ..ToolEnd::default()
                }));
            }
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        }));
        // This agent takes words mid-turn, and pictures with a message.
        driver.sees = true;
        let (bridge, board) = bridge(driver);
        let options = options("s1");
        let first = coding(vec![user("start")]);
        assert_eq!(run(&bridge, &first, &options).0, Ok(Step::Tools));

        let image = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let second = coding(vec![
            user("start"),
            crate::attachments::user_message("like this", vec![image], 0),
        ]);
        let (step, wrote) = run(&bridge, &second, &options);
        assert_eq!(step, Ok(Step::Done));
        // Nothing was steered; the message went as a turn of its own, with
        // its picture.
        assert!(lock(&board.steered).is_empty());
        assert_eq!(*lock(&board.sent), ["start", "like this"]);
        assert_eq!(lock(&board.pictures)[1], ["AAAA"]);
        assert!(wrote.text().ends_with("re: like this"), "{}", wrote.text());
        assert_eq!(lock(&board.opened).len(), 1);
    }

    /// A conversation can leave an agent for another model and come back.
    /// What the user said meanwhile was answered by that model: the agent
    /// is told of the exchange and acts only on what is still unanswered.
    /// A session nothing has used for a while is closed, so that the
    /// agent's program need not stay in memory, and the next message to it
    /// continues the agent's own session with only what is new.
    #[test]
    fn a_session_left_unused_is_put_to_rest_and_taken_up_again() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        })));
        let options = options("s1");
        assert_eq!(
            run(&bridge, &coding(vec![user("one")]), &options).0,
            Ok(Step::Done)
        );
        assert!(bridge.has_sessions());

        // Used a moment ago: left alone, however often it is looked at.
        assert_eq!(bridge.rest_idle(Duration::from_secs(600)), 0);
        assert_eq!(*lock(&board.closed), 0);
        // Unused for as long as the limit: closed.
        assert_eq!(bridge.rest_idle(Duration::ZERO), 1);
        assert_eq!(*lock(&board.closed), 1);
        assert!(!bridge.has_sessions());
        assert_eq!(bridge.rest_idle(Duration::ZERO), 0, "already at rest");

        let next = coding(vec![user("one"), reply("re: one"), user("two")]);
        assert_eq!(run(&bridge, &next, &options).0, Ok(Step::Done));
        let opened = lock(&board.opened).clone();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].resume, None);
        assert_eq!(
            opened[1].resume.as_deref(),
            Some("agent-session-1"),
            "the agent's own session is continued"
        );
        // Only what is new is said to it, with nothing about a conversation
        // it is told it joined late.
        assert_eq!(lock(&board.sent).last().map(String::as_str), Some("two"));

        // A conversation that is no longer the one the session was in is
        // not continued in it.
        assert_eq!(bridge.rest_idle(Duration::ZERO), 1);
        let other = coding(vec![user("something else entirely")]);
        assert_eq!(run(&bridge, &other, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened)[2].resume, None);
    }

    // -- What an agent leaves running in the background --------------------

    /// An agent that starts its tests in the background, says so and ends
    /// its turn. Asked again after the wait, it answers what the result is.
    fn leaves_tests_running() -> ScriptedDriver {
        let mut driver = ScriptedDriver::new(Arc::new(|text, events, _| {
            if text.contains("left running in the background") {
                let _ = events.send(Event::Text(
                    "The tests passed, so the work is done.".to_owned(),
                ));
                let _ = events.send(done());
                return;
            }
            if text.contains("later") {
                let _ = events.send(Event::Text("Noted.".to_owned()));
                let _ = events.send(done());
                return;
            }
            let _ = events.send(Event::ToolStarted(shell("t1", "cargo test")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "t1".to_owned(),
                output: "Running in the background.".to_owned(),
                background: true,
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::Text(
                "The tests are running; I will report when they are done.".to_owned(),
            ));
            let _ = events.send(done());
        }));
        driver.confirms = true;
        driver
    }

    /// Runs the first request of [`leaves_tests_running`]: the call that
    /// started the tests, recorded as begun and not as ended.
    fn start_the_tests(bridge: &Bridge, context: &llm::Context, options: &agent::RequestOptions) {
        let (step, first) = run(bridge, context, options);
        assert_eq!(step, Ok(Step::Tools));
        assert_eq!(
            first.tools(),
            [("ag_t1".to_owned(), "muse_bash".to_owned())]
        );
        let started = bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect("what the agent showed for it");
        assert_eq!(
            background_of(&BTreeMap::new(), Some(&started)),
            Background::Started,
            "left running, and said to be"
        );
    }

    fn passed() -> ToolEnd {
        ToolEnd {
            id: "t1".to_owned(),
            output: "test result: ok. 12 passed".to_owned(),
            ..ToolEnd::default()
        }
    }

    /// The end of an agent's turn is not the end of the work while a command
    /// it started is still running. The run waits for the command's own end,
    /// hands that on as a result, and starts the agent's next turn with it.
    #[test]
    fn what_an_agent_leaves_running_is_waited_for_and_then_handed_to_it() {
        let (bridge, board) = bridge(leaves_tests_running());
        let context = coding(vec![user("run the tests")]);
        let options = options("s1");
        start_the_tests(&bridge, &context, &options);
        // Nothing is closed under a command that is still running.
        assert_eq!(bridge.rest_idle(Duration::ZERO), 0);

        // The tests end a moment after the agent's turn does.
        let reporter = {
            let board = Arc::clone(&board);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                lock(&board.ended).push(passed());
            })
        };
        let waited = Instant::now();
        let (step, second) = run(&bridge, &context, &options);
        reporter.join().expect("reporter");
        assert!(waited.elapsed() >= Duration::from_millis(150), "it waited");
        // The agent's last words, marked as a report on the way, and then
        // the command's end as a call of its own.
        assert_eq!(step, Ok(Step::Tools));
        let said = second.text();
        assert!(said.contains("I will report when they are done."), "{said}");
        assert!(said.contains("`cargo test`"), "{said}");
        assert!(said.contains("not the end of the work"), "{said}");
        let ended = second
            .wrote
            .iter()
            .find_map(|wrote| match wrote {
                Wrote::Tool {
                    id,
                    name,
                    arguments,
                } => Some((id.clone(), name.clone(), arguments.clone())),
                _ => None,
            })
            .expect("the end, as a call");
        assert_eq!(ended.0, "ag_t1-end");
        assert_eq!(ended.1, "muse_bash");
        assert_eq!(ended.2.get("command"), Some(&json!("cargo test")));
        assert_eq!(
            background_of(&ended.2, None),
            Background::Ended {
                call: "ag_t1".to_owned(),
                confirmed: true
            }
        );
        let result = bridge
            .await_call("ag_t1-end", &options.cancellation, &no_update())
            .expect("how it ended");
        assert_eq!(
            result.content[0].plain_text(),
            Some("test result: ok. 12 passed")
        );

        // The agent is told, in a turn started for it, and answers.
        let (step, third) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(third.text(), "The tests passed, so the work is done.");
        let sent = lock(&board.sent).clone();
        assert_eq!(sent.len(), 2, "{sent:#?}");
        for expected in [
            "left running in the background",
            "`cargo test` ended without error",
            "12 passed",
            "not the user",
        ] {
            assert!(sent[1].contains(expected), "{expected}: {}", sent[1]);
        }
        // Nothing is running now, so nothing is waited for again.
        assert_eq!(*lock(&board.interrupts), 0);
        assert_eq!(bridge.rest_idle(Duration::ZERO), 1);
    }

    /// The wait may be over a moment after its last result was handed on,
    /// with the next request already asking. The agent is told the result
    /// all the same: a request that finds the wait ending starts the
    /// agent's turn itself.
    #[test]
    fn a_wait_that_ends_while_the_next_request_is_asking_still_tells_the_agent() {
        let (bridge, board) = bridge(leaves_tests_running());
        *lock(&bridge.watch_lag) = Duration::from_millis(250);
        let context = coding(vec![user("run the tests")]);
        let options = options("s1");
        start_the_tests(&bridge, &context, &options);
        lock(&board.ended).push(passed());
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        bridge
            .await_call("ag_t1-end", &options.cancellation, &no_update())
            .expect("how it ended");
        // The wait is still ending when this asks.
        let (step, third) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        assert!(
            third
                .text()
                .ends_with("The tests passed, so the work is done."),
            "{:?}",
            third.text()
        );
        assert_eq!(lock(&board.sent).len(), 2);
    }

    /// Stopping the run stops the wait at once. The agent's session is kept
    /// and the command goes on running in it; its end, reported later, is
    /// the first thing of the next turn.
    #[test]
    fn stopping_the_run_stops_the_wait_for_what_was_left_running() {
        let (bridge, board) = bridge(leaves_tests_running());
        let context = coding(vec![user("run the tests")]);
        let mut request = options("s1");
        start_the_tests(&bridge, &context, &request);

        request.cancellation = agent::CancellationToken::default();
        let stopper = {
            let cancellation = request.cancellation.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                cancellation.cancel();
            })
        };
        let waited = Instant::now();
        let (step, _) = run(&bridge, &context, &request);
        stopper.join().expect("stopper");
        assert_eq!(step, Err(Stop::Cancelled));
        assert!(
            waited.elapsed() < Duration::from_secs(3),
            "{:?}",
            waited.elapsed()
        );
        // Its own turn was over: there was nothing of the agent's to stop,
        // and its session is still there.
        assert_eq!(*lock(&board.interrupts), 0);
        assert_eq!(*lock(&board.closed), 0);

        // The tests end while nobody is waiting. The next message's turn
        // begins with their result.
        lock(&board.ended).push(passed());
        let next = coding(vec![
            user("run the tests"),
            reply("The tests are running; I will report when they are done."),
            user("later: anything to add?"),
        ]);
        let (step, said) = run(&bridge, &next, &options("s1"));
        assert_eq!(step, Ok(Step::Tools));
        assert_eq!(
            said.tools(),
            [("ag_t1-end".to_owned(), "muse_bash".to_owned())]
        );
        let request = options("s1");
        bridge
            .await_call("ag_t1-end", &request.cancellation, &no_update())
            .expect("how it ended");
        let (step, rest) = run(&bridge, &next, &request);
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(rest.text(), "Noted.");
    }

    /// A command that never ends (a server) is not waited for without end:
    /// past the limit it is recorded as unconfirmed, neither passed nor
    /// failed, and the agent is told nobody waited longer.
    #[test]
    fn a_command_that_does_not_end_is_given_up_on_and_said_to_be_unconfirmed() {
        let (bridge, board) = bridge(leaves_tests_running());
        bridge.set_background_wait(Duration::from_millis(120));
        let context = coding(vec![user("run the tests")]);
        let options = options("s1");
        start_the_tests(&bridge, &context, &options);

        let (step, second) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Tools));
        let arguments = second
            .wrote
            .iter()
            .find_map(|wrote| match wrote {
                Wrote::Tool { arguments, .. } => Some(arguments.clone()),
                _ => None,
            })
            .expect("the call that stands for its end");
        assert_eq!(
            background_of(&arguments, None),
            Background::Ended {
                call: "ag_t1".to_owned(),
                confirmed: false
            }
        );
        let result = bridge
            .await_call("ag_t1-end", &options.cancellation, &no_update())
            .expect("what is known");
        let text = result.content[0].plain_text().unwrap_or_default();
        assert!(text.contains("how it ended is not known"), "{text}");

        let (step, _) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        let sent = lock(&board.sent).clone();
        assert!(
            sent[1].contains("was still running") && sent[1].contains("is not known here"),
            "{}",
            sent[1]
        );
        // It is not waited for a second time.
        let next = coding(vec![
            user("run the tests"),
            reply("The tests passed, so the work is done."),
            user("later: anything to add?"),
        ]);
        let started = Instant::now();
        assert_eq!(run(&bridge, &next, &options).0, Ok(Step::Done));
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    /// An agent that does not report how what it leaves running ends is not
    /// waited on: there would be nothing to wait for. The call is still
    /// recorded as begun, not as ended.
    #[test]
    fn an_agent_that_reports_no_ends_is_not_waited_on() {
        let mut driver = leaves_tests_running();
        driver.confirms = false;
        let (bridge, board) = bridge(driver);
        let context = coding(vec![user("run the tests")]);
        let options = options("s1");
        start_the_tests(&bridge, &context, &options);
        let started = Instant::now();
        let (step, second) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            second.text(),
            "The tests are running; I will report when they are done."
        );
        assert_eq!(lock(&board.sent).len(), 1);
    }

    /// What says a recorded call left a command running, and what says one
    /// reports its end.
    #[test]
    fn a_recorded_call_says_whether_it_left_something_running() {
        let none = BTreeMap::new();
        assert_eq!(background_of(&none, None), Background::No);
        let ordinary = agent::ToolResult::text("ok");
        assert_eq!(background_of(&none, Some(&ordinary)), Background::No);
        // An agent's own argument for it, as Claude Code's shell tool has.
        let asked = BTreeMap::from([("run_in_background".to_owned(), json!(true))]);
        assert_eq!(background_of(&asked, Some(&ordinary)), Background::Started);
        let not_asked = BTreeMap::from([("run_in_background".to_owned(), json!(false))]);
        assert_eq!(background_of(&not_asked, Some(&ordinary)), Background::No);
    }

    #[test]
    fn an_agent_is_told_what_another_model_answered_while_it_was_away() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {}", text.len())));
            let _ = events.send(done());
        })));
        let options = options("s1");
        let first = coding(vec![user("one")]);
        assert_eq!(run(&bridge, &first, &options).0, Ok(Step::Done));

        // Two requests answered elsewhere, then one for the agent.
        let back = coding(vec![
            user("one"),
            reply("the agent's own answer"),
            user("two"),
            reply("another model's answer to two"),
            user("three"),
            reply("and to three"),
            user("four"),
        ]);
        assert_eq!(run(&bridge, &back, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 1, "the same agent session");
        let sent = lock(&board.sent)[1].clone();
        assert!(
            sent.starts_with("While you were out of this conversation"),
            "{sent}"
        );
        assert!(sent.contains("User: two"), "{sent}");
        assert!(
            sent.contains("Assistant: another model's answer to two"),
            "{sent}"
        );
        assert!(sent.contains("User: three"), "{sent}");
        assert!(sent.contains("Assistant: and to three"), "{sent}");
        // Not what the agent said itself, and the request to act on is last.
        assert!(!sent.contains("the agent's own answer"), "{sent}");
        assert!(!sent.contains("User: one"), "{sent}");
        assert!(
            sent.ends_with("The message to act on now:\n\nfour"),
            "{sent}"
        );

        // Two messages the agent has not answered are both its to act on.
        let more = coding(vec![
            user("one"),
            reply("the agent's own answer"),
            user("two"),
            reply("another model's answer to two"),
            user("three"),
            reply("and to three"),
            user("four"),
            reply("re: four"),
            user("five"),
            user("six"),
        ]);
        assert_eq!(run(&bridge, &more, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.sent)[2], "five\n\nsix");
    }

    #[test]
    fn a_later_run_continues_the_agents_session_and_a_forgotten_one_starts_over() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-agents-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let memory = directory.join("agent-sessions.json");
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let options = options("session-7");

        let (first, _) = bridge(ScriptedDriver::new(Arc::clone(&play)));
        first.set_memory(Some(memory.clone()));
        let context = coding(vec![user("one")]);
        assert_eq!(run(&first, &context, &options).0, Ok(Step::Done));
        let remembered = fs::read_to_string(&memory).expect("memory file");
        assert!(remembered.contains("agent-session-1"), "{remembered}");
        // Ids and counts only: nothing of the conversation.
        assert!(!remembered.contains("one\""), "{remembered}");

        // GoshCoder restarted and the session continued.
        let (second, board) = bridge(ScriptedDriver::new(Arc::clone(&play)));
        second.set_memory(Some(memory.clone()));
        let continued = coding(vec![user("one"), reply("re: one"), user("two")]);
        assert_eq!(run(&second, &continued, &options).0, Ok(Step::Done));
        assert_eq!(
            lock(&board.opened)[0].resume.as_deref(),
            Some("agent-session-1")
        );
        assert_eq!(
            *lock(&board.sent),
            ["two"],
            "the agent already has the rest"
        );

        // An agent that no longer has the session is told the story so far.
        let mut forgetful = ScriptedDriver::new(play);
        forgetful.forgets = true;
        let (third, board) = bridge(forgetful);
        third.set_memory(Some(memory));
        assert_eq!(run(&third, &continued, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened)[0].resume, None);
        let sent = lock(&board.sent);
        assert!(sent[0].contains("User: one"), "{}", sent[0]);
        assert!(sent[0].ends_with("two"), "{}", sent[0]);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn cancelling_interrupts_the_agent_and_the_session_goes_on() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, board| {
            if text.contains("slow") {
                let _ = events.send(Event::ToolStarted(shell("t1", "sleep 600")));
                board.interrupted();
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: "t1".to_owned(),
                    output: "interrupted".to_owned(),
                    is_error: true,
                    diff: String::new(),
                    background: false,
                }));
                let _ = events.send(Event::Finished(Finish {
                    outcome: Outcome::Cancelled,
                    usage: llm::Usage::default(),
                }));
            } else {
                let _ = events.send(Event::Text("ok".to_owned()));
                let _ = events.send(done());
            }
        })));
        let options = options("s1");
        let context = coding(vec![user("something slow")]);
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        options.cancellation.cancel();
        let stopped = bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect_err("stopped");
        assert_eq!(stopped, "interrupted");
        assert_eq!(*lock(&board.interrupts), 1);

        // The next message goes to the same session.
        let next = coding(vec![user("something slow"), user("now a quick one")]);
        let (step, reply) = run(&bridge, &next, &test_support::options("s1"));
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(reply.text(), "ok");
        assert_eq!(lock(&board.opened).len(), 1);
        assert_eq!(*lock(&board.closed), 0);
    }

    #[test]
    fn an_agent_that_will_not_stop_is_closed_and_started_again() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            if text.ends_with("stuck") {
                let _ = events.send(Event::ToolStarted(shell("t1", "sleep 600")));
                // Never ends, whatever it is told. The sender is kept alive.
                thread::sleep(Duration::from_secs(5));
                let _ = events.send(Event::Text(String::new()));
            } else {
                let _ = events.send(Event::Text("ok".to_owned()));
                let _ = events.send(done());
            }
        })));
        let options = options("s1");
        let context = coding(vec![user("get stuck")]);
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        options.cancellation.cancel();
        let started = Instant::now();
        let stopped = bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect_err("given up on");
        assert_eq!(stopped, "Operation aborted");
        assert!(started.elapsed() < Duration::from_secs(3), "bounded wait");

        let next = coding(vec![
            user("get stuck"),
            reply("Request was aborted"),
            user("try again"),
        ]);
        let (step, reply) = run(&bridge, &next, &test_support::options("s1"));
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(reply.text(), "ok");
        assert_eq!(*lock(&board.closed), 1, "the stuck session was closed");
        assert_eq!(lock(&board.opened).len(), 2);
        // The new session is told what the conversation was.
        assert!(lock(&board.sent)[1].contains("User: get stuck"));
    }

    #[test]
    fn a_lost_agent_fails_the_turn_and_the_next_message_starts_another() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text("Starting.".to_owned()));
            if !text.ends_with("vanish") {
                let _ = events.send(done());
            }
            // Returning without a finish: the channel closes.
        })));
        let options = options("s1");
        let context = coding(vec![user("vanish")]);
        let (step, partial) = run(&bridge, &context, &options);
        let Err(Stop::Failed(message)) = step else {
            panic!("expected a failure, got {step:?}");
        };
        assert!(message.contains("stopped answering"), "{message}");
        // What it said before it went is still shown.
        assert_eq!(partial.text(), "Starting.");

        let next = coding(vec![user("vanish"), user("again")]);
        assert_eq!(run(&bridge, &next, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened).len(), 2);
    }

    #[test]
    fn a_message_added_while_the_agent_works_steers_its_turn() {
        let (bridge, board) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::ToolStarted(shell("t1", "ls")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "t1".to_owned(),
                output: "a".to_owned(),
                ..ToolEnd::default()
            }));
            // Kept open long enough for the steering message to arrive.
            thread::sleep(Duration::from_millis(250));
            let _ = events.send(Event::Text("done".to_owned()));
            let _ = events.send(done());
        })));
        let options = options("s1");
        let context = coding(vec![user("look around")]);
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect("result");
        let steered = coding(vec![user("look around"), user("only the tests, please")]);
        assert_eq!(run(&bridge, &steered, &options).0, Ok(Step::Done));
        assert_eq!(*lock(&board.steered), ["only the tests, please"]);
        assert_eq!(lock(&board.sent).len(), 1, "no second turn was started");
    }

    #[test]
    fn work_billed_elsewhere_than_the_agents_sign_in_is_said_once() {
        let (bridge, _) = bridge(ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        })));
        bridge.set_billing_note(Some(Arc::new(|provider| {
            Some(format!("{provider} bills a key."))
        })));
        let options = options("s1");
        let (step, first) = run(&bridge, &coding(vec![user("one")]), &options);
        assert_eq!(step, Ok(Step::Done));
        assert_eq!(first.text(), "> muse-code bills a key.\n\nre: one");
        let (_, second) = run(
            &bridge,
            &coding(vec![user("one"), reply("re: one"), user("two")]),
            &options,
        );
        assert_eq!(second.text(), "re: two");
        // A consultation is paid as the advisor's settings pin it, and
        // those are shown where it is chosen.
        let consult = llm::Context {
            tools: Vec::new(),
            ..coding(vec![user("advise")])
        };
        bridge.set_billing_note(Some(Arc::new(|_| Some("again".to_owned()))));
        let (_, advice) = run(&bridge, &consult, &options);
        assert_eq!(advice.text(), "re: advise");
    }

    /// A request in Planner's planning phase: the plan-submission tool is
    /// among the tools.
    fn planning(messages: Vec<llm::Message>) -> llm::Context {
        let mut context = coding(messages);
        context.tools.push(llm::Tool {
            name: crate::plannotator::SUBMIT_TOOL_NAME.to_owned(),
            ..context.tools[0].clone()
        });
        context
    }

    #[test]
    fn full_permissions_are_the_users_choice_and_never_a_consultations() {
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let mut scripted = ScriptedDriver::new(play);
        scripted.switches = true;
        let (bridge, board) = bridge(scripted);
        let options = options("s1");
        // Asking is where every session starts.
        assert_eq!(bridge.permissions(), Permissions::Ask);
        assert_eq!(Permissions::parse("yolo"), Some(Permissions::Full));
        assert_eq!(Permissions::parse("read-only"), None, "not a choice");
        let (_, first) = run(&bridge, &coding(vec![user("one")]), &options);
        assert_eq!(first.text(), "re: one");
        assert_eq!(lock(&board.opened)[0].permissions, Permissions::Ask);

        // Chosen in the middle of a conversation: the agent's session is
        // told, and the reply says what now holds.
        bridge.set_permissions(Permissions::Full);
        let (_, second) = run(
            &bridge,
            &coding(vec![user("one"), reply("re: one"), user("two")]),
            &options,
        );
        assert_eq!(*lock(&board.switched), [Permissions::Full]);
        assert_eq!(lock(&board.opened).len(), 1, "the same session");
        assert!(
            second
                .text()
                .starts_with("> the scripted agent is running with full permissions"),
            "{}",
            second.text()
        );
        assert!(second.text().ends_with("re: two"));
        // Said when it starts, not with every message.
        let (_, third) = run(
            &bridge,
            &coding(vec![
                user("one"),
                reply("re: one"),
                user("two"),
                reply("re: two"),
                user("three"),
            ]),
            &options,
        );
        assert_eq!(third.text(), "re: three");

        // A consultation is read-only whatever was chosen.
        let consult = llm::Context {
            tools: Vec::new(),
            ..coding(vec![user("advise")])
        };
        assert_eq!(run(&bridge, &consult, &options).0, Ok(Step::Done));
        let opened = lock(&board.opened);
        assert_eq!(opened.last().expect("a session").role, Role::Consult);
        assert_eq!(
            opened.last().expect("a session").permissions,
            Permissions::ReadOnly
        );
        // Only the two a user can choose are ever set.
        bridge.set_permissions(Permissions::ReadOnly);
        assert_eq!(bridge.permissions(), Permissions::Ask);
    }

    /// The names of the MCP servers each session was opened with.
    fn opened_with(board: &Board) -> Vec<(Role, Permissions, Vec<String>)> {
        lock(&board.opened)
            .iter()
            .map(|spec| {
                (
                    spec.role,
                    spec.permissions,
                    spec.mcp_servers
                        .iter()
                        .map(|server| server.name.clone())
                        .collect(),
                )
            })
            .collect()
    }

    /// With the advisor on, an agent that takes servers is given the
    /// helper it consults the advisor through, and is told what it is for
    /// once. A consultation and a plan are given no server, this one
    /// included, and an agent that takes none is not told of a tool it does
    /// not have.
    #[test]
    fn with_the_advisor_on_an_agent_is_given_the_helper_and_told_of_it_once() {
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {}", text.len())));
            let _ = events.send(done());
        });
        let mut scripted = ScriptedDriver::new(Arc::clone(&play));
        scripted.takes = true;
        scripted.switches = true;
        let (bridge, board) = bridge(scripted);
        bridge.set_mcp_servers(vec![mcp_server("files")]);
        bridge.set_advisor_helper(mcp_server(crate::agents_relay::SERVER));
        let options = options("s1");

        // The advisor is off: the user's server and nothing else.
        assert_eq!(
            run(&bridge, &coding(vec![user("one")]), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(
            opened_with(&board),
            [(Role::Coding, Permissions::Ask, vec!["files".to_owned()])]
        );
        assert!(!lock(&board.sent)[0].contains("this session has an advisor"));

        // Turned on: the session is given the helper too, and the agent is
        // told, in what is sent to it and not in what the user reads.
        bridge.set_advises(true);
        let two = vec![user("one"), reply("re: 3"), user("two")];
        assert_eq!(
            run(&bridge, &coding(two.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(
            lock(&board.switched_servers).last(),
            Some(&vec!["files".to_owned(), "goshcoder".to_owned()])
        );
        let sent = lock(&board.sent).clone();
        assert!(
            sent[1].starts_with("two\n\nA note from GoshCoder"),
            "{}",
            sent[1]
        );
        assert!(sent[1].ends_with(ADVISOR_NOTE));
        // Said once.
        let mut three = two;
        three.extend([reply("re: 3"), user("three")]);
        assert_eq!(
            run(&bridge, &coding(three.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(lock(&board.sent)[2], "three");

        // A plan is made with no server at all.
        three.extend([reply("re: 5"), user("four")]);
        assert_eq!(run(&bridge, &planning(three), &options).0, Ok(Step::Done));
        assert_eq!(
            lock(&board.switched_servers).last(),
            Some(&Vec::<String>::new())
        );

        // An agent that takes no servers gets none, and is told of none.
        let (bridge, board) = self::bridge(ScriptedDriver::new(play));
        bridge.set_advisor_helper(mcp_server(crate::agents_relay::SERVER));
        bridge.set_advises(true);
        assert_eq!(
            run(&bridge, &coding(vec![user("one")]), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(
            opened_with(&board),
            [(Role::Coding, Permissions::Ask, Vec::<String>::new())]
        );
        assert_eq!(lock(&board.sent)[0], "one");
    }

    #[test]
    fn the_users_mcp_servers_go_with_work_that_may_act_and_with_nothing_else() {
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!(
                "re: {}",
                text.lines().last().unwrap_or(text)
            )));
            let _ = events.send(done());
        });
        let mut scripted = ScriptedDriver::new(play);
        scripted.takes = true;
        scripted.switches = true;
        scripted.leaves_out = vec!["remote (it takes no servers reached over HTTP)".to_owned()];
        let (bridge, board) = bridge(scripted);
        bridge.set_mcp_servers(vec![mcp_server("files"), mcp_server("search")]);
        let options = options("s1");
        let both = vec!["files".to_owned(), "search".to_owned()];

        // The work itself, where it may act, is given them. What the agent
        // could not take is said, once.
        let (_, first) = run(&bridge, &coding(vec![user("one")]), &options);
        assert_eq!(
            opened_with(&board),
            [(Role::Coding, Permissions::Ask, both.clone())]
        );
        assert_eq!(
            first.text(),
            "> the scripted agent was not given this MCP server: remote (it takes no servers reached over HTTP).\n\nre: one"
        );
        let (_, second) = run(
            &bridge,
            &coding(vec![user("one"), reply("re: one"), user("two")]),
            &options,
        );
        assert_eq!(second.text(), "re: two");

        // A plan is made read-only: the session gives its servers up, and
        // has them back when the plan is carried out.
        let so_far = vec![user("one"), reply("re: one"), user("two"), reply("re: two")];
        let mut asked = so_far.clone();
        asked.push(user("three"));
        assert_eq!(
            run(&bridge, &planning(asked.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(*lock(&board.switched), [Permissions::ReadOnly]);
        assert_eq!(*lock(&board.switched_servers), [Vec::<String>::new()]);
        asked.extend([reply("re: three"), user("four")]);
        assert_eq!(
            run(&bridge, &coding(asked.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(
            *lock(&board.switched),
            [Permissions::ReadOnly, Permissions::Ask]
        );
        assert_eq!(lock(&board.switched_servers)[1], both);

        // The servers changed (one was taken out of the configuration):
        // the session is told with the next message, and only then.
        bridge.set_mcp_servers(vec![mcp_server("files")]);
        asked.extend([reply("re: four"), user("five")]);
        assert_eq!(
            run(&bridge, &coding(asked.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(lock(&board.switched_servers)[2], ["files"]);
        asked.extend([reply("re: five"), user("six")]);
        assert_eq!(
            run(&bridge, &coding(asked.clone()), &options).0,
            Ok(Step::Done)
        );
        assert_eq!(
            lock(&board.switched).len(),
            3,
            "nothing changed, nothing said"
        );

        // With full permissions it still acts, and still has them.
        bridge.set_permissions(Permissions::Full);
        asked.extend([reply("re: six"), user("seven")]);
        assert_eq!(run(&bridge, &coding(asked), &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.switched)[3], Permissions::Full);
        assert_eq!(lock(&board.switched_servers)[3], ["files"]);

        // A consultation is never given any, whatever is set up, and
        // neither is work that begins as a plan.
        let consult = llm::Context {
            tools: Vec::new(),
            ..coding(vec![user("advise")])
        };
        assert_eq!(run(&bridge, &consult, &options).0, Ok(Step::Done));
        assert_eq!(
            run(
                &bridge,
                &planning(vec![user("plan it")]),
                &test_support::options("s2")
            )
            .0,
            Ok(Step::Done)
        );
        let opened = opened_with(&board);
        assert_eq!(opened.len(), 3, "one session each: {opened:?}");
        assert_eq!(
            opened[1],
            (Role::Consult, Permissions::ReadOnly, Vec::new())
        );
        assert_eq!(opened[2], (Role::Coding, Permissions::ReadOnly, Vec::new()));

        // What is printed of a session's servers is their names: what the
        // user put in `env` is not in it.
        let shown = format!("{:?}", lock(&board.opened)[0]);
        assert!(
            shown.contains("files") && shown.contains("API_KEY"),
            "{shown}"
        );
        assert!(!shown.contains("s3cret-value"), "{shown}");
    }

    #[test]
    fn an_agent_that_takes_no_servers_is_given_none_and_the_user_is_told_once() {
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let (bridge, board) = bridge(ScriptedDriver::new(play));
        let options = options("s1");
        // With nothing set up there is nothing to say.
        let (_, quiet) = run(
            &bridge,
            &coding(vec![user("zero")]),
            &test_support::options("s0"),
        );
        assert_eq!(quiet.text(), "re: zero");

        bridge.set_mcp_servers(vec![mcp_server("files")]);
        let (_, first) = run(&bridge, &coding(vec![user("one")]), &options);
        assert_eq!(
            first.text(),
            "> the scripted agent uses the MCP servers set up in the scripted agent itself: the ones set up in GoshCoder are not passed to it.\n\nre: one"
        );
        // Once for a session, not with every message.
        let (_, second) = run(
            &bridge,
            &coding(vec![user("one"), reply("re: one"), user("two")]),
            &options,
        );
        assert_eq!(second.text(), "re: two");
        // A consultation and a plan would not have had them anyway.
        let consult = llm::Context {
            tools: Vec::new(),
            ..coding(vec![user("advise")])
        };
        let (_, advised) = run(&bridge, &consult, &options);
        assert!(!advised.text().contains("MCP"), "{}", advised.text());
        let (_, planned) = run(
            &bridge,
            &planning(vec![user("plan it")]),
            &test_support::options("s2"),
        );
        assert!(
            !planned.text().contains("MCP servers"),
            "{}",
            planned.text()
        );
        // No session of it was ever given a server.
        assert!(
            opened_with(&board)
                .iter()
                .all(|(_, _, servers)| servers.is_empty())
        );
    }

    #[test]
    fn an_agent_that_cannot_change_a_sessions_permissions_gets_another_session() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-agents-permissions-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let memory = directory.join("agent-sessions.json");
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {}", text.len())));
            let _ = events.send(done());
        });
        // This one cannot switch in place.
        let (first, board) = bridge(ScriptedDriver::new(Arc::clone(&play)));
        first.set_memory(Some(memory.clone()));
        let options = options("s1");
        assert_eq!(
            run(&first, &coding(vec![user("one")]), &options).0,
            Ok(Step::Done)
        );
        first.set_permissions(Permissions::Full);
        let continued = coding(vec![user("one"), reply("re: 3"), user("two")]);
        assert_eq!(run(&first, &continued, &options).0, Ok(Step::Done));
        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[1].permissions, Permissions::Full);
        // Not the old session under a new name: a new one, told the story.
        assert_eq!(opened[1].resume, None);
        assert_eq!(*lock(&board.closed), 1);
        let sent = lock(&board.sent);
        assert!(
            sent[1].contains("User: one") && sent[1].ends_with("two"),
            "{}",
            sent[1]
        );
        drop((opened, sent));

        // A later run continues a session only with what it had when it
        // was left: here full, so a run that asks starts its own.
        let (later, board) = bridge(ScriptedDriver::new(Arc::clone(&play)));
        later.set_memory(Some(memory.clone()));
        assert_eq!(run(&later, &continued, &options).0, Ok(Step::Done));
        assert_eq!(lock(&board.opened)[0].resume, None);
        let (same, board) = bridge(ScriptedDriver::new(play));
        same.set_memory(Some(memory));
        same.set_permissions(Permissions::Ask);
        let again = coding(vec![
            user("one"),
            reply("re: 3"),
            user("two"),
            reply("re: x"),
            user("three"),
        ]);
        assert_eq!(run(&same, &again, &options).0, Ok(Step::Done));
        // The session left asking is the one continued when asking.
        let opened = lock(&board.opened);
        assert_eq!(opened[0].permissions, Permissions::Ask);
        assert!(opened[0].resume.is_some(), "continued as it was left");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn while_a_plan_is_made_the_agent_reads_and_answers_with_the_plan() {
        let mut scripted = ScriptedDriver::new(Arc::new(|text, events, board| {
            if text.ends_with("plan it") {
                // It tries to change something, and has a question.
                let _ = events.send(Event::Asked(write_ask("a1", "w1")));
                let reply = board.reply_to("a1");
                let _ = events.send(Event::Text(format!("{reply:?} ")));
                let _ = events.send(Event::Asked(Ask {
                    id: "q1".to_owned(),
                    tool: None,
                    title: "A question".to_owned(),
                    detail: String::new(),
                    kind: AskKind::Questions(vec![Question {
                        id: "q".to_owned(),
                        text: "Which?".to_owned(),
                        ..Question::default()
                    }]),
                    token: Value::Null,
                }));
                let answered = matches!(board.reply_to("q1"), Reply::Answers(_));
                let _ = events.send(Event::Text(format!("answered={answered}")));
            } else {
                let _ = events.send(Event::Text("doing it".to_owned()));
            }
            let _ = events.send(done());
        }));
        scripted.switches = true;
        let (bridge, board) = bridge(scripted);
        // Someone is there to answer, and would say yes to anything.
        bridge.set_asker(Some(Arc::new(|ask, _| match &ask.kind {
            AskKind::Approval(_) => Reply::Choice {
                id: "allow".to_owned(),
                feedback: String::new(),
            },
            AskKind::Questions(_) => Reply::Answers(vec![Answer::default()]),
        })));
        // Full permissions are for the work, not for planning it.
        bridge.set_permissions(Permissions::Full);
        let options = options("s1");
        let (_, planned) = run(&bridge, &planning(vec![user("plan it")]), &options);
        assert_eq!(lock(&board.opened)[0].permissions, Permissions::ReadOnly);
        let sent = lock(&board.sent)[0].clone();
        assert!(
            sent.starts_with("[Planning] Do not change anything yet"),
            "{sent}"
        );
        assert!(sent.ends_with("plan it"));
        // The change was refused without the user being asked; the question
        // was theirs to answer.
        assert!(planned.text().contains("reject"), "{}", planned.text());
        assert!(
            planned.text().ends_with("answered=true"),
            "{}",
            planned.text()
        );

        // The plan approved, the same session does the work, as chosen.
        let executing = coding(vec![user("plan it"), reply("the plan"), user("go")]);
        let (_, done) = run(&bridge, &executing, &options);
        assert!(done.text().ends_with("doing it"), "{}", done.text());
        assert_eq!(*lock(&board.switched), [Permissions::Full]);
        assert_eq!(lock(&board.sent)[1], "go");
        assert_eq!(lock(&board.opened).len(), 1);
    }

    #[test]
    fn a_message_an_agent_cannot_take_mid_turn_is_sent_when_the_turn_is_over() {
        let mut scripted = ScriptedDriver::new(Arc::new(|text, events, _| {
            if text == "look around" {
                let _ = events.send(Event::ToolStarted(shell("t1", "ls")));
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: "t1".to_owned(),
                    output: "a".to_owned(),
                    ..ToolEnd::default()
                }));
                let _ = events.send(Event::Text("Two files.".to_owned()));
            } else {
                let _ = events.send(Event::Text(format!("About \"{text}\": none.")));
            }
            let _ = events.send(done());
        }));
        scripted.waits = true;
        let (bridge, board) = bridge(scripted);
        let options = options("s1");
        let context = coding(vec![user("look around")]);
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        bridge
            .await_call("ag_t1", &options.cancellation, &no_update())
            .expect("result");
        // Said while the agent was at work.
        let added = coding(vec![user("look around"), user("any tests?")]);
        let (step, wrote) = run(&bridge, &added, &options);
        assert_eq!(step, Ok(Step::Done));
        // The turn ends as it would have, then the message gets its own, and
        // both are this one reply.
        assert_eq!(wrote.text(), "Two files.\n\nAbout \"any tests?\": none.");
        assert_eq!(*lock(&board.sent), ["look around", "any tests?"]);
        assert!(lock(&board.steered).is_empty());
        assert_eq!(lock(&board.opened).len(), 1, "the same agent session");
        assert_eq!(*lock(&board.closed), 0);
    }

    #[test]
    fn a_session_the_agent_says_it_no_longer_has_is_started_over_once() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-agents-lost-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let memory = directory.join("agent-sessions.json");
        let options = options("session-9");
        let play: Play = Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        });
        let (first, _) = bridge(ScriptedDriver::new(play));
        first.set_memory(Some(memory.clone()));
        assert_eq!(
            run(&first, &coding(vec![user("one")]), &options).0,
            Ok(Step::Done)
        );

        // An agent that opens the session it is asked for, and only finds
        // out in the turn that it does not have it.
        let (second, board) = bridge(ScriptedDriver::new(Arc::new(|text, events, board| {
            let resumed = lock(&board.opened)
                .last()
                .is_some_and(|spec| spec.resume.is_some());
            let _ = events.send(if resumed {
                Event::Finished(Finish::failed(Failure::new(
                    FailureKind::NoSession,
                    "no such session",
                )))
            } else {
                Event::Text(format!("re: {text}"))
            });
            let _ = events.send(done());
        })));
        second.set_memory(Some(memory.clone()));
        let continued = coding(vec![user("one"), reply("re: one"), user("two")]);
        let (step, wrote) = run(&second, &continued, &options);
        assert_eq!(step, Ok(Step::Done));
        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].resume.as_deref(), Some("agent-session-1"));
        assert_eq!(opened[1].resume, None, "not asked for again");
        let sent = lock(&board.sent);
        assert_eq!(sent[0], "two");
        // The new session is told what the old one knew.
        assert!(
            sent[1].contains("User: one") && sent[1].ends_with("two"),
            "{}",
            sent[1]
        );
        assert!(wrote.text().starts_with("re: "), "{}", wrote.text());
        drop((opened, sent));
        // The same when the agent is gone before it takes the message.
        let mut losing = ScriptedDriver::new(Arc::new(|text, events, _| {
            let _ = events.send(Event::Text(format!("re: {text}")));
            let _ = events.send(done());
        }));
        losing.loses = true;
        let (lost, board) = bridge(losing);
        lost.set_memory(Some(memory.clone()));
        assert_eq!(run(&lost, &continued, &options).0, Ok(Step::Done));
        let opened = lock(&board.opened);
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[1].resume, None);
        let sent = lock(&board.sent);
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].contains("User: one") && sent[0].ends_with("two"),
            "{}",
            sent[0]
        );
        drop((opened, sent));
        // A failure that is not a missing session is not retried.
        let (third, board) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Finished(Finish::failed(Failure::other("broken"))));
        })));
        third.set_memory(Some(memory));
        assert_eq!(
            run(&third, &continued, &options).0,
            Err(Stop::Failed("broken".to_owned()))
        );
        assert_eq!(lock(&board.opened).len(), 1);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn answers_are_read_as_choices_or_as_the_users_own_words() {
        let ask = write_ask("a1", "w1");
        // A choice, by its id.
        assert_eq!(
            answer_with(&ask, |_| Some("allow".to_owned())),
            Reply::Choice {
                id: "allow".to_owned(),
                feedback: String::new()
            }
        );
        // Anything else is a refusal with that note for the model.
        assert_eq!(
            answer_with(&ask, |prompt| {
                assert!(prompt.free_text);
                assert_eq!(prompt.options.len(), 2);
                Some("use tabs".to_owned())
            }),
            Reply::Choice {
                id: "reject".to_owned(),
                feedback: "use tabs".to_owned()
            }
        );
        assert_eq!(answer_with(&ask, |_| None), Reply::Dismissed);

        let questions = Ask {
            kind: AskKind::Questions(vec![
                Question {
                    id: "q1".to_owned(),
                    header: "Greeting".to_owned(),
                    text: "Which?".to_owned(),
                    options: vec![
                        ("hello".to_owned(), String::new()),
                        ("good morning".to_owned(), String::new()),
                    ],
                    multiple: false,
                },
                Question {
                    id: "q2".to_owned(),
                    header: String::new(),
                    text: "Where?".to_owned(),
                    options: vec![
                        ("docs".to_owned(), String::new()),
                        ("src".to_owned(), String::new()),
                    ],
                    multiple: true,
                },
            ]),
            ..ask
        };
        let mut given = vec!["Docs, src", "HELLO"];
        let reply = answer_with(&questions, |_| given.pop().map(str::to_owned));
        assert_eq!(
            reply,
            Reply::Answers(vec![
                Answer {
                    question: "q1".to_owned(),
                    selected: vec!["hello".to_owned()],
                    text: String::new()
                },
                Answer {
                    question: "q2".to_owned(),
                    selected: vec!["docs".to_owned(), "src".to_owned()],
                    text: String::new()
                },
            ])
        );
        // Not an option: the words themselves.
        let mut given = vec!["tests", "howdy"];
        let Reply::Answers(answers) = answer_with(&questions, |_| given.pop().map(str::to_owned))
        else {
            panic!("answers");
        };
        assert_eq!(answers[0].text, "howdy");
        assert!(answers[0].selected.is_empty());
        // Leaving any question dismisses the lot.
        let mut given = vec!["hello"];
        assert_eq!(
            answer_with(&questions, |_| given.pop().map(str::to_owned)),
            Reply::Dismissed
        );
    }

    #[test]
    fn a_desk_shows_one_prompt_at_a_time_and_lets_go_when_cancelled() {
        let desk = Desk::new();
        let asker = desk.asker();
        let cancellation = agent::CancellationToken::default();
        let ask = write_ask("a1", "w1");
        let waiting = {
            let asker = Arc::clone(&asker);
            let cancellation = cancellation.clone();
            let ask = ask.clone();
            thread::spawn(move || asker(&ask, &cancellation))
        };
        let prompt = loop {
            if let Some(prompt) = desk.current() {
                break prompt;
            }
            thread::sleep(TICK);
        };
        assert_eq!(prompt.title, "Change this file?");
        assert_eq!(prompt.detail, "hello.txt");
        desk.submit(prompt.id, Some("allow".to_owned()));
        assert!(matches!(
            waiting.join().expect("asker"),
            Reply::Choice { id, .. } if id == "allow"
        ));
        assert_eq!(desk.current(), None);

        // A cancelled turn withdraws its question.
        let waiting = {
            let cancellation = cancellation.clone();
            thread::spawn(move || asker(&ask, &cancellation))
        };
        while desk.current().is_none() {
            thread::sleep(TICK);
        }
        cancellation.cancel();
        assert_eq!(waiting.join().expect("asker"), Reply::Dismissed);
        assert_eq!(desk.current(), None);
    }

    #[test]
    fn tool_calls_are_read_for_what_they_do() {
        let arguments = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), json!(value)))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            classify("shell", &arguments(&[("command", "cargo test")])),
            Activity::Shell {
                command: "cargo test".to_owned()
            }
        );
        assert_eq!(
            classify("Edit", &arguments(&[("file_path", "src/a.rs")])),
            Activity::Edit {
                path: "src/a.rs".to_owned()
            }
        );
        assert_eq!(
            classify("write_file", &arguments(&[("path", "a.txt")])),
            Activity::Write {
                path: "a.txt".to_owned()
            }
        );
        assert_eq!(
            classify("Read", &arguments(&[("file_path", "a.txt")])),
            Activity::Read {
                path: "a.txt".to_owned()
            }
        );
        assert_eq!(
            classify("Grep", &arguments(&[("pattern", "TODO")])),
            Activity::Search {
                pattern: "TODO".to_owned()
            }
        );
        assert_eq!(
            classify("web_fetch", &arguments(&[("url", "x")])),
            Activity::Other
        );

        // A tool GoshCoder has no counterpart for keeps the agent's name.
        let (name, recorded_arguments) = recorded(
            "muse_",
            &ToolStart {
                id: "x".to_owned(),
                name: "web.fetch".to_owned(),
                arguments: arguments(&[("url", "https://example.com")]),
                ..ToolStart::default()
            },
        );
        assert_eq!(name, "muse_web_fetch");
        assert_eq!(
            recorded_arguments,
            arguments(&[("url", "https://example.com")])
        );
        // One that has is read by the argument that tool is read by.
        let (name, recorded_arguments) = recorded(
            "muse_",
            &ToolStart {
                id: "y".to_owned(),
                name: "Edit".to_owned(),
                arguments: arguments(&[("file_path", "a.rs")]),
                activity: Activity::Edit {
                    path: "a.rs".to_owned(),
                },
                label: String::new(),
            },
        );
        assert_eq!(name, "muse_edit");
        assert_eq!(recorded_arguments.get("path"), Some(&json!("a.rs")));
        assert_eq!(recorded_arguments.get("file_path"), Some(&json!("a.rs")));
        // Ids are made safe for any provider a log is later replayed to.
        assert_eq!(call_id("call:1/x"), "ag_call_1_x");
    }

    /// Full permissions in every session is one saved word, in the user's
    /// own file. Anything else in that file, or no file, is asking.
    #[test]
    fn the_level_saved_for_every_session_is_ask_unless_the_user_saved_full() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-agent-settings-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let path = directory.join("extensions").join("agent-settings.json");
        assert_eq!(saved_permissions(&path), Permissions::Ask);

        save_permissions(&path, Permissions::Full).expect("saved");
        assert_eq!(saved_permissions(&path), Permissions::Full);
        assert_eq!(
            fs::read_to_string(&path).expect("the file"),
            "{\"permissions\":\"full\"}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        save_permissions(&path, Permissions::Ask).expect("saved");
        assert_eq!(saved_permissions(&path), Permissions::Ask);
        // Read-only is not a level anyone saves: it is kept as asking.
        save_permissions(&path, Permissions::ReadOnly).expect("saved");
        assert_eq!(saved_permissions(&path), Permissions::Ask);

        for unusable in [
            "",
            "full",
            "{\"permissions\": true}",
            "{\"permissions\": \"read-only\"}",
            "{\"permissions\": \"everything\"}",
            "[\"full\"]",
        ] {
            fs::write(&path, unusable).expect("written");
            assert_eq!(saved_permissions(&path), Permissions::Ask, "{unusable:?}");
        }
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn the_models_an_agent_lists_are_kept_for_the_catalog() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-agent-models-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let path = directory.join("extensions").join("agent-models.json");
        // Nothing kept, and nothing listed, read as nothing.
        assert!(noted_models(&path).is_empty());
        note_models(&path, "antigravity", &[]);
        assert!(!path.exists());

        let pair = |id: &str, name: &str| (id.to_owned(), name.to_owned());
        note_models(
            &path,
            "antigravity",
            &[
                pair("gemini-pro", "Gemini Pro"),
                // "Whatever the agent uses" is GoshCoder's own entry.
                pair(DEFAULT_MODEL, "Default"),
                pair("gemini-flash", ""),
                pair("bad\u{7}id", "Bell"),
                pair("", "Nameless"),
            ],
        );
        note_models(
            &path,
            "muse-code",
            &[pair("muse-spark-1.3", "Muse Spark 1.3")],
        );
        let kept = noted_models(&path);
        assert_eq!(
            kept.get("antigravity"),
            Some(&vec![
                pair("gemini-pro", "Gemini Pro"),
                pair("gemini-flash", "gemini-flash")
            ])
        );
        assert_eq!(kept.get("muse-code").map(Vec::len), Some(1));
        // A later list replaces the provider's, and only that provider's.
        note_models(
            &path,
            "antigravity",
            &[pair("gemini-ultra", "Gemini Ultra")],
        );
        let kept = noted_models(&path);
        assert_eq!(
            kept.get("antigravity"),
            Some(&vec![pair("gemini-ultra", "Gemini Ultra")])
        );
        assert_eq!(kept.get("muse-code").map(Vec::len), Some(1));
        // The file names models and nothing else.
        let text = fs::read_to_string(&path).expect("the file");
        let document = serde_json::from_str::<Value>(&text).expect("JSON");
        assert_eq!(
            document["providers"]["antigravity"],
            json!([{"id": "gemini-ultra", "name": "Gemini Ultra"}])
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn a_change_is_shown_as_the_lines_that_differ() {
        assert_eq!(
            line_diff("one\ntwo\nthree\n", "one\n2\ntwo and a half\nthree\n"),
            "@@ -2,1 +2,2 @@\n-two\n+2\n+two and a half"
        );
        // A new file is all additions; the same text is no change.
        assert_eq!(line_diff("", "a\nb"), "@@ -1,0 +1,2 @@\n+a\n+b");
        assert_eq!(line_diff("same\n", "same\n"), "");
        assert_eq!(clip_lines("a\nb\nc\nd", 2), "a\nb\n… 2 more lines");
        assert_eq!(clip_lines("a\nb", 2), "a\nb");
    }

    #[test]
    fn audit_search_tool_relativizes_workspace_path_and_root() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-agents-search-{}-{}",
            std::process::id(),
            now_millis()
        ));
        fs::create_dir_all(dir.join("src")).expect("dir");
        let inside = dir.join("src").to_string_lossy().into_owned();
        let root = dir.to_string_lossy().into_owned();
        let (bridge, _board) = bridge(ScriptedDriver::new(Arc::new(move |_, events, _| {
            let _ = events.send(Event::ToolStarted(ToolStart {
                id: "s1".to_owned(),
                name: "Grep".to_owned(),
                arguments: BTreeMap::from([
                    ("pattern".to_owned(), json!("TODO")),
                    ("path".to_owned(), json!(inside.clone())),
                ]),
                activity: Activity::Search {
                    pattern: "TODO".to_owned(),
                },
                label: String::new(),
            }));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "s1".to_owned(),
                output: "match".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::ToolStarted(ToolStart {
                id: "s2".to_owned(),
                name: "Grep".to_owned(),
                arguments: BTreeMap::from([
                    ("pattern".to_owned(), json!("fn")),
                    ("path".to_owned(), json!(root.clone())),
                ]),
                activity: Activity::Search {
                    pattern: "fn".to_owned(),
                },
                label: String::new(),
            }));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "s2".to_owned(),
                output: "match".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(done());
        })));
        bridge.set_workspace(Some(dir.clone()));
        let context = coding(vec![user("search")]);
        let options = options("s-search");
        let mut paths = Vec::new();
        while paths.len() < 2 {
            let (step, wrote) = run(&bridge, &context, &options);
            assert_eq!(step, Ok(Step::Tools));
            for item in &wrote.wrote {
                if let Wrote::Tool { id, arguments, .. } = item {
                    if let Some(path) = arguments.get("path").and_then(Value::as_str) {
                        paths.push(path.to_owned());
                    }
                    bridge
                        .await_call(id, &options.cancellation, &no_update())
                        .expect("search tool");
                }
            }
        }
        assert_eq!(paths, vec!["src".to_owned(), ".".to_owned()]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn audit_multi_background_steer_preserves_completed_command_summary() {
        let mut driver = ScriptedDriver::new(Arc::new(|text, events, _| {
            if text.contains("user steer") {
                let _ = events.send(Event::Text("got steer".to_owned()));
                let _ = events.send(done());
                return;
            }
            let _ = events.send(Event::ToolStarted(shell("b1", "cargo test unit")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "b1".to_owned(),
                output: "Running in the background.".to_owned(),
                background: true,
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::ToolStarted(shell("b2", "cargo test slow")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "b2".to_owned(),
                output: "Running in the background.".to_owned(),
                background: true,
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::Text("Both running.".to_owned()));
            let _ = events.send(done());
        }));
        driver.confirms = true;
        let (bridge, board) = bridge(driver);
        bridge.set_background_wait(Duration::from_secs(30));
        let context = coding(vec![user("start both")]);
        let options = options("s-steer");
        // Drain initial b1 and b2 starts (they may arrive in one or two tool
        // batches depending on thread scheduling).
        let mut drained = Vec::new();
        while drained.len() < 2 {
            let (step, wrote) = run(&bridge, &context, &options);
            assert_eq!(step, Ok(Step::Tools));
            for (id, _) in wrote.tools() {
                bridge
                    .await_call(&id, &options.cancellation, &no_update())
                    .expect("bg start");
                drained.push(id);
            }
        }
        assert_eq!(drained, vec!["ag_b1".to_owned(), "ag_b2".to_owned()]);
        // Complete b1 while b2 keeps running.
        lock(&board.ended).push(ToolEnd {
            id: "b1".to_owned(),
            output: "unit: 5 passed".to_owned(),
            ..ToolEnd::default()
        });
        assert_eq!(run(&bridge, &context, &options).0, Ok(Step::Tools));
        bridge
            .await_call("ag_b1-end", &options.cancellation, &no_update())
            .expect("b1 end");
        // User speaks while watch is still waiting on b2.
        let steered = coding(vec![
            user("start both"),
            reply("Both running."),
            user("user steer: also check logs"),
        ]);
        let (step, _) = run(&bridge, &steered, &options);
        assert_eq!(step, Ok(Step::Done));
        let sent = lock(&board.sent).clone();
        assert_eq!(sent.len(), 2, "{sent:#?}");
        assert!(
            sent[1].contains("unit: 5 passed") && sent[1].contains("user steer: also check logs"),
            "b1 completion summary must not be dropped when user steers: {}",
            sent[1]
        );
    }

    #[test]
    fn bridge_refuses_arbitrator_session_without_enforced_read_only() {
        let mut driver = ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Text("unrestricted".to_owned()));
            let _ = events.send(done());
        }));
        driver.unheld = true; // holds_to_reading() == false
        let (bridge, board) = bridge(driver);
        let mut options = options("sess-1-arbitrator");
        options.required_auth = Some(crate::catalog::AuthMechanism::AgentLogin);
        let context = llm::Context {
            system_prompt: crate::advisor::ARBITRATOR_SYSTEM_PROMPT.to_owned(),
            messages: vec![user("Resolve deadlock")],
            tools: Vec::new(),
        };
        let (step, _) = run(&bridge, &context, &options);
        match step {
            Err(Stop::Failed(err)) => assert!(
                err.to_lowercase().contains("read-only")
                    && err.to_lowercase().contains("arbitrator"),
                "unexpected error: {err}"
            ),
            other => panic!("expected fail-closed refusal for unsafe arbitrator, got {other:?}"),
        }
        assert!(
            lock(&board.sent).is_empty(),
            "no prompt may be dispatched to an unheld arbitrator session"
        );
    }

    #[test]
    fn bridge_separates_session_tokens_from_context_occupancy_and_clears_allowance_on_auth_change()
    {
        let driver = ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Context(ContextUsage {
                occupancy: ContextOccupancy::Measured(348_215),
                window: Some(1_048_576),
            }));
            let _ = events.send(Event::SessionTokens(SessionTokens {
                input: 1_200_000,
                output: 300_000,
                reasoning: 300_000,
                cache_read: 0,
                cache_write: 0,
                total: 1_800_000,
            }));
            let _ = events.send(Event::Text("Done.".to_owned()));
            let _ = events.send(done());
        }));
        let (bridge, _board) = bridge(driver);
        let context = coding(vec![user("compile kernel")]);
        let options = options("sess-metrics");
        let (step, _) = run(&bridge, &context, &options);
        assert_eq!(step, Ok(Step::Done));

        let ctx = bridge
            .context_usage(crate::agents_muse::PROVIDER_ID, "default", "sess-metrics")
            .expect("context usage");
        assert_eq!(ctx.occupancy, ContextOccupancy::Measured(348_215));
        assert_eq!(ctx.window, Some(1_048_576));

        let sess_tok =
            bridge.session_tokens(crate::agents_muse::PROVIDER_ID, "default", "sess-metrics");
        assert_eq!(sess_tok.effective_total(), 1_800_000);
        assert_ne!(
            sess_tok.effective_total(),
            348_215,
            "session tokens must never be conflated with active context occupancy"
        );

        let allow = bridge.allowance(crate::agents_muse::PROVIDER_ID);
        assert_eq!(allow.kind, AllowanceKind::Unavailable);
        bridge.on_auth_changed(crate::agents_muse::PROVIDER_ID);
    }

    #[test]
    fn allowance_slot_guards_stale_probes_against_live_pushes_and_clears() {
        let slot = AllowanceSlot::default();
        let snap = |rem: f64| AllowanceSnapshot {
            provider: "muse-code".to_owned(),
            auth_scope: "agent-signin:pro".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: Some("pro".to_owned()),
            windows: vec![AllowanceWindow::from_remaining_percent(
                "window", rem, None, false,
            )],
            note: None,
            fetched_at_ms: 1_000,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        };

        // 1. Uncontested probe commits cleanly and advances revision.
        let rev0 = slot.revision();
        assert!(slot.set_if_unchanged(rev0, snap(62.0)));
        assert_eq!(slot.get().unwrap().windows[0].remaining_percent, Some(62.0));
        assert_ne!(slot.revision(), rev0);

        // 2. Stale probe started before a live push is rejected.
        let rev_before_push = slot.revision();
        slot.set(snap(58.0));
        assert!(!slot.set_if_unchanged(rev_before_push, snap(62.0)));
        assert_eq!(slot.get().unwrap().windows[0].remaining_percent, Some(58.0));

        // 3. Stale probe started before clear_allowance() cannot resurrect old data.
        let rev_before_clear = slot.revision();
        slot.clear();
        assert!(slot.get().is_none());
        assert!(!slot.set_if_unchanged(rev_before_clear, snap(58.0)));
        assert!(slot.get().is_none());

        // 4. Stale probe started before an in-place quota-error update is rejected.
        let rev_before_update = slot.revision();
        slot.update(|guard| *guard = Some(snap(0.0)));
        assert!(!slot.set_if_unchanged(rev_before_update, snap(50.0)));
        assert_eq!(slot.get().unwrap().windows[0].remaining_percent, Some(0.0));
    }

    #[test]
    fn humanize_model_name_handles_arbitrary_model_ids_without_hardcoding_versions() {
        assert_eq!(humanize_model_name("gpt-6.3-astra", None), "Astra 6.3");
        assert_eq!(
            humanize_model_name("openai/gpt-6.3-astra", None),
            "Astra 6.3"
        );
        assert_eq!(
            humanize_model_name("gpt-7.2-nova-pro", None),
            "Nova 7.2 Pro"
        );
        assert_eq!(humanize_model_name("gpt-5.4", None), "GPT-5.4");
        assert_eq!(humanize_model_name("gpt-5.4-mini", None), "GPT-5.4 Mini");
        assert_eq!(humanize_model_name("gpt-5.3-codex", None), "GPT-5.3 Codex");
        assert_eq!(
            humanize_model_name("claude-opus-5-5-20260915", None),
            "Opus 5.5"
        );
        assert_eq!(
            humanize_model_name("anthropic/claude-opus-5-5", None),
            "Opus 5.5"
        );
        assert_eq!(
            humanize_model_name("anthropic/claude-haiku-5-5", None),
            "Haiku 5.5"
        );
        assert_eq!(
            humanize_model_name("muse-wonder-full-1.0", None),
            "Wonder Full 1.0"
        );
        assert_eq!(humanize_model_name("muse-ember-1.1", None), "Ember 1.1");
        assert_eq!(
            humanize_model_name("google/gemini-neon", None),
            "Gemini Neon"
        );
        assert_eq!(humanize_model_name("typesafe/jev-1.14", None), "Jev 1.14");
        assert_eq!(humanize_model_name("default", None), "Unverified model");
        assert_eq!(
            humanize_model_name("codex-cli/default", None),
            "Unverified model"
        );
        assert_eq!(humanize_model_name("o3-mini", None), "o3 Mini");
    }

    #[test]
    fn codex_claude_and_muse_config_resolution_detects_models_aliases_changes_and_missing_metadata()
    {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-ident-test-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let codex_home = root.join("codex-home");
        let claude_home = root.join("claude-home");
        let muse_home = root.join("muse-home");
        let ws = root.join("ws");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::create_dir_all(&claude_home).unwrap();
        std::fs::create_dir_all(&muse_home).unwrap();
        std::fs::create_dir_all(ws.join(".codex")).unwrap();

        // 1. Codex missing config.toml -> Unverified (never guessed or hardcoded!).
        let env_missing = |k: &str| match k {
            "CODEX_HOME" => Some(codex_home.to_string_lossy().into_owned()),
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        };
        let unv =
            resolve_agent_model_identity_with_env("codex-cli", "default", Some(&ws), &env_missing);
        assert_eq!(unv.source, ModelIdentitySource::Unverified);
        assert_eq!(unv.resolved_id, None);
        assert_eq!(unv.display_model_name(), "Unverified model");

        // 2. Codex config.toml with top-level model + active profile + forced_login_method.
        std::fs::write(
            codex_home.join("config.toml"),
            r#"
# User Codex config
model = "gpt-5.4"
model_reasoning_effort = "high"
forced_login_method = "chatgpt"
profile = "engineering"

[profiles.engineering]
model = "gpt-6.3-astra"
model_reasoning_effort = "xhigh"
"#,
        )
        .unwrap();
        let resolved_codex =
            resolve_agent_model_identity_with_env("codex-cli", "default", Some(&ws), &env_missing);
        assert_eq!(resolved_codex.source, ModelIdentitySource::ConfiguredAgent);
        assert_eq!(resolved_codex.resolved_id.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(resolved_codex.display_model_name(), "Astra 6.3");
        assert_eq!(resolved_codex.effective_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            resolved_codex.billing_detail.as_deref(),
            Some("ChatGPT subscription")
        );

        // 3. Project-local .codex/config.toml overrides global model without manual display-name edits.
        std::fs::write(
            ws.join(".codex/config.toml"),
            "model = \"gpt-7.0-aurora\"\nmodel_reasoning_effort = \"max\"\n",
        )
        .unwrap();
        let overridden =
            resolve_agent_model_identity_with_env("codex-cli", "default", Some(&ws), &env_missing);
        assert_eq!(overridden.resolved_id.as_deref(), Some("gpt-7.0-aurora"));
        assert_eq!(overridden.display_model_name(), "Aurora 7.0");
        assert_eq!(overridden.effective_effort.as_deref(), Some("max"));
        let _ = std::fs::remove_file(ws.join(".codex/config.toml"));

        // 4. Claude Code: alias `opus` without pinned env is honestly Unverified (never guessed as 5.5).
        let env_claude_bare = |k: &str| match k {
            "CLAUDE_CONFIG_DIR" => Some(claude_home.to_string_lossy().into_owned()),
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        };
        let opus_unv = resolve_agent_model_identity_with_env(
            "claude-code",
            "opus",
            Some(&ws),
            &env_claude_bare,
        );
        assert_eq!(opus_unv.source, ModelIdentitySource::Unverified);
        assert_eq!(opus_unv.resolved_id, None);
        assert_eq!(opus_unv.display_model_name(), "Opus");

        // 5. Claude Code: pinning ANTHROPIC_DEFAULT_OPUS_MODEL resolves alias `opus` cleanly.
        let env_claude_pinned = |k: &str| match k {
            "CLAUDE_CONFIG_DIR" => Some(claude_home.to_string_lossy().into_owned()),
            "ANTHROPIC_DEFAULT_OPUS_MODEL" => Some("claude-opus-5-5-20260915".to_owned()),
            "CLAUDE_CODE_EFFORT_LEVEL" => Some("xhigh".to_owned()),
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        };
        let opus_cfg = resolve_agent_model_identity_with_env(
            "claude-code",
            "opus",
            Some(&ws),
            &env_claude_pinned,
        );
        assert_eq!(opus_cfg.source, ModelIdentitySource::ConfiguredAgent);
        assert_eq!(
            opus_cfg.resolved_id.as_deref(),
            Some("claude-opus-5-5-20260915")
        );
        assert_eq!(opus_cfg.display_model_name(), "Opus 5.5");
        assert_eq!(opus_cfg.effective_effort.as_deref(), Some("xhigh"));

        // 6. Claude Code: settings.json concrete model resolves `default` and updates when edited.
        std::fs::write(
            claude_home.join("settings.json"),
            r#"{"model": "claude-sonnet-4-6", "effortLevel": "high"}"#,
        )
        .unwrap();
        let claude_def = resolve_agent_model_identity_with_env(
            "claude-code",
            "default",
            Some(&ws),
            &env_claude_bare,
        );
        assert_eq!(claude_def.source, ModelIdentitySource::ConfiguredAgent);
        assert_eq!(claude_def.resolved_id.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(claude_def.display_model_name(), "Sonnet 4.6");

        // 7. Muse Code: settings.json resolves `default`; explicit model stays ConfiguredExplicit.
        let env_muse = |k: &str| match k {
            "MUSE_HOME" => Some(muse_home.to_string_lossy().into_owned()),
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        };
        let muse_unv =
            resolve_agent_model_identity_with_env("muse-code", "default", Some(&ws), &env_muse);
        assert_eq!(muse_unv.source, ModelIdentitySource::Unverified);
        std::fs::write(
            muse_home.join("settings.json"),
            r#"{"modelId": "muse-wonder-full-1.0"}"#,
        )
        .unwrap();
        let muse_cfg =
            resolve_agent_model_identity_with_env("muse-code", "default", Some(&ws), &env_muse);
        assert_eq!(muse_cfg.source, ModelIdentitySource::ConfiguredAgent);
        assert_eq!(
            muse_cfg.resolved_id.as_deref(),
            Some("muse-wonder-full-1.0")
        );
        assert_eq!(muse_cfg.display_model_name(), "Wonder Full 1.0");

        let muse_exp = resolve_agent_model_identity_with_env(
            "muse-code",
            "muse-ember-1.1",
            Some(&ws),
            &env_muse,
        );
        assert_eq!(muse_exp.source, ModelIdentitySource::ConfiguredExplicit);
        assert_eq!(muse_exp.display_model_name(), "Ember 1.1");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r23_p0_03_reentrant_sink_callbacks_do_not_deadlock() {
        struct ReentrantSink {
            bridge: Arc<Bridge>,
            thinking_hits: usize,
            text_hits: usize,
            tool_hits: usize,
            usage_hits: usize,
        }
        impl Sink for ReentrantSink {
            fn text(&mut self, _delta: &str) -> Result<(), String> {
                let _ = self.bridge.has_finished_unobserved_call(&BTreeSet::new());
                self.text_hits += 1;
                Ok(())
            }
            fn thinking(&mut self, _delta: &str) -> Result<(), String> {
                let _ = self.bridge.has_finished_unobserved_call(&BTreeSet::new());
                self.thinking_hits += 1;
                Ok(())
            }
            fn tool(
                &mut self,
                _id: &str,
                _name: &str,
                _arguments: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                let _ = self.bridge.has_finished_unobserved_call(&BTreeSet::new());
                self.tool_hits += 1;
                Ok(())
            }
            fn usage(&mut self, _usage: llm::Usage) {
                let _ = self.bridge.has_finished_unobserved_call(&BTreeSet::new());
                self.usage_hits += 1;
            }
        }

        let (bridge, _board) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Thinking("Checking...".to_owned()));
            let _ = events.send(Event::Text("Running command.".to_owned()));
            let _ = events.send(Event::ToolStarted(shell("t-r23", "echo ok")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "t-r23".to_owned(),
                output: "ok".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::Text("All done.".to_owned()));
            let _ = events.send(Event::Finished(Finish {
                outcome: Outcome::Completed,
                usage: llm::Usage {
                    input: 10,
                    output: 5,
                    ..llm::Usage::default()
                },
            }));
        })));
        let context = coding(vec![user("run check")]);
        let options = options("r23-p0-03-session");
        let mut sink = ReentrantSink {
            bridge: Arc::clone(&bridge),
            thinking_hits: 0,
            text_hits: 0,
            tool_hits: 0,
            usage_hits: 0,
        };
        let step1 = bridge.run(&model("default"), &context, &options, &mut sink);
        assert_eq!(step1, Ok(Step::Tools));
        // Deliver the tool result and finish the turn so `usage` & post-tool `text` also run.
        let _tool_res = bridge
            .await_call(&call_id("t-r23"), &options.cancellation, &no_update())
            .expect("tool finishes cleanly");
        let step2 = bridge.run(&model("default"), &context, &options, &mut sink);
        assert_eq!(step2, Ok(Step::Done));
        assert!(sink.thinking_hits >= 1);
        assert!(sink.text_hits >= 2);
        assert_eq!(sink.tool_hits, 1);
        assert_eq!(sink.usage_hits, 1);
    }

    #[test]
    fn r24_p0_02_p0_03_live_session_callback_and_concurrent_final_event() {
        use std::sync::Barrier;

        // (1) R24-P0-02: Coding-session `Sink::text` calling `bridge.close_live_coding_sessions()`
        //     AND billing callback calling `close_live_coding_sessions()` MUST NOT deadlock!
        let (b1, _board1) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::Text("hi".to_owned()));
            let _ = events.send(done());
        })));
        let b1_bill = Arc::clone(&b1);
        b1.set_billing_note(Some(Arc::new(move |_| {
            b1_bill.close_live_coding_sessions();
            Some("billing-note-ok".to_owned())
        })));
        struct ClosingSink {
            bridge: Arc<Bridge>,
            closed: bool,
        }
        impl Sink for ClosingSink {
            fn text(&mut self, _delta: &str) -> Result<(), String> {
                if !self.closed {
                    self.closed = true;
                    self.bridge.close_live_coding_sessions();
                }
                Ok(())
            }
            fn thinking(&mut self, _delta: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(
                &mut self,
                _id: &str,
                _name: &str,
                _arguments: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _usage: llm::Usage) {}
        }
        let (done_tx, done_rx) = mpsc::channel();
        let b1_run = Arc::clone(&b1);
        thread::spawn(move || {
            let ctx = coding(vec![user("trigger close")]);
            let opts = options("r24-p0-02-sess");
            let mut sink = ClosingSink {
                bridge: Arc::clone(&b1_run),
                closed: false,
            };
            let res = b1_run.run(&model("default"), &ctx, &opts, &mut sink);
            let _ = done_tx.send(res.is_ok() || matches!(res, Err(Stop::Cancelled)));
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).expect(
                "R24-P0-02: close_live_coding_sessions inside billing/sink MUST NOT deadlock!"
            ),
            "R24-P0-02: run must finish cleanly after closing session"
        );

        // (2) R24-P0-03: Deterministic barrier-controlled concurrent `Event::Text("B")` +
        //     `Event::Finished` arriving DURING unlocked `sink.text("A")` MUST deliver `"AB"`!
        let entered_sink_a = Arc::new(Barrier::new(2));
        let sent_b_and_finish = Arc::new(Barrier::new(2));
        let ea_drv = Arc::clone(&entered_sink_a);
        let sb_drv = Arc::clone(&sent_b_and_finish);
        let (b2, _board2) = bridge(ScriptedDriver::new(Arc::new(move |_, events, _| {
            let _ = events.send(Event::Text("A".to_owned()));
            ea_drv.wait();
            let _ = events.send(Event::Text("B".to_owned()));
            let _ = events.send(done());
            sb_drv.wait();
        })));
        struct RacingTextSink {
            bridge: Arc<Bridge>,
            entered_a: Arc<Barrier>,
            sent_b: Arc<Barrier>,
            gated: bool,
            accumulated: String,
        }
        impl Sink for RacingTextSink {
            fn text(&mut self, delta: &str) -> Result<(), String> {
                self.accumulated.push_str(delta);
                if !self.gated && delta == "A" {
                    self.gated = true;
                    self.entered_a.wait();
                    self.sent_b.wait();
                    // Deterministically wait until pump thread records `Finished` into TurnState.
                    let deadline = std::time::Instant::now() + Duration::from_secs(2);
                    let mut saw_finished = false;
                    loop {
                        let live_arc = lock(&self.bridge.live).values().next().cloned();
                        let finished = live_arc.is_some_and(|l| {
                            lock(&l)
                                .turn
                                .as_ref()
                                .is_some_and(|t| lock(&t.state).finish.is_some())
                        });
                        if finished {
                            saw_finished = true;
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        thread::yield_now();
                    }
                    assert!(
                        saw_finished,
                        "R25-P2-02: pump thread MUST record TurnState.finish within deadline!"
                    );
                }
                Ok(())
            }
            fn thinking(&mut self, _delta: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(
                &mut self,
                _id: &str,
                _name: &str,
                _arguments: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _usage: llm::Usage) {}
        }
        let ctx2 = coding(vec![user("deliver AB")]);
        let opts2 = options("r24-p0-03-sess");
        let mut sink2 = RacingTextSink {
            bridge: Arc::clone(&b2),
            entered_a: entered_sink_a,
            sent_b: sent_b_and_finish,
            gated: false,
            accumulated: String::new(),
        };
        let step2 = b2.run(&model("default"), &ctx2, &opts2, &mut sink2);
        assert_eq!(step2, Ok(Step::Done));
        assert_eq!(
            sink2.accumulated, "AB",
            "R24-P0-03: concurrent final text 'B' arriving during sink.text('A') MUST NOT be dropped!"
        );

        // (3) R24-P0-03: Tool call IDs MUST be registered in `bridge.calls` BEFORE `sink.tool`
        //     runs, AND rolled back cleanly if `sink.tool` returns `Err`!
        let (b3, _board3) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::ToolStarted(shell("t-r24-err", "echo hi")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "t-r24-err".to_owned(),
                output: "hi".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(done());
        })));
        struct ToolInspectSink {
            bridge: Arc<Bridge>,
            saw_registered: bool,
            fail: bool,
        }
        impl Sink for ToolInspectSink {
            fn text(&mut self, _delta: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _delta: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(
                &mut self,
                id: &str,
                _name: &str,
                _arguments: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                self.saw_registered = lock(&self.bridge.calls).contains_key(id);
                if self.fail {
                    Err("sink rejected tool".to_owned())
                } else {
                    Ok(())
                }
            }
            fn usage(&mut self, _usage: llm::Usage) {}
        }
        let mut sink3 = ToolInspectSink {
            bridge: Arc::clone(&b3),
            saw_registered: false,
            fail: true,
        };
        let step3 = b3.run(
            &model("default"),
            &coding(vec![user("tool err")]),
            &options("r24-p0-03-tool"),
            &mut sink3,
        );
        assert!(
            matches!(step3, Err(Stop::Failed(_))),
            "sink.tool error must fail the step: {step3:?}"
        );
        assert!(
            sink3.saw_registered,
            "R24-P0-03: tool call_id MUST be registered in bridge.calls BEFORE sink.tool executes!"
        );
        assert!(
            lock(&b3.calls).is_empty(),
            "R24-P0-03: failed sink.tool MUST roll back registered call_id from bridge.calls!"
        );
    }

    #[test]
    fn r25_p0_01_p1_07_p1_08_bridge_reentrancy_continuation_and_tool_observation() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        // Custom driver whose `LiveContext::context()`, `Session::close()`, and `Driver::open()`
        // can each reenter `bridge.close_live_coding_sessions()` to prove ZERO `Live` mutex is
        // held across any external callback!
        struct ReentrantLiveCtx {
            bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
            hits: Arc<AtomicUsize>,
        }
        impl LiveContext for ReentrantLiveCtx {
            fn context(&self) -> ContextUsage {
                self.hits.fetch_add(1, Ordering::SeqCst);
                if let Some(b) = lock(&self.bridge_slot).as_ref().cloned() {
                    b.close_live_coding_sessions();
                }
                ContextUsage {
                    occupancy: ContextOccupancy::Measured(42),
                    window: Some(1000),
                }
            }
        }
        struct ReentrantSession {
            bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
            ctx_hits: Arc<AtomicUsize>,
            close_hits: Arc<AtomicUsize>,
            turn_count: Arc<AtomicUsize>,
            reenter_on_close: bool,
        }
        impl Session for ReentrantSession {
            fn id(&self) -> String {
                "reentrant-sess".to_owned()
            }
            fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
                Some(Arc::new(ReentrantLiveCtx {
                    bridge_slot: Arc::clone(&self.bridge_slot),
                    hits: Arc::clone(&self.ctx_hits),
                }))
            }
            fn send(&mut self, _prompt: &str, _effort: &str) -> Result<Running, Failure> {
                self.turn_count.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Event::Text("ok".to_owned()));
                let _ = tx.send(done());
                Ok(Running {
                    events: rx,
                    control: Arc::new(NoopControl),
                })
            }
            fn close(&mut self) {
                self.close_hits.fetch_add(1, Ordering::SeqCst);
                if self.reenter_on_close
                    && let Some(b) = lock(&self.bridge_slot).as_ref().cloned()
                {
                    b.close_live_coding_sessions();
                }
            }
        }
        struct NoopControl;
        impl Control for NoopControl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Err(Failure::new(FailureKind::Later, "later"))
            }
        }
        struct ReentrantDriver {
            bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
            ctx_hits: Arc<AtomicUsize>,
            close_hits: Arc<AtomicUsize>,
            turn_count: Arc<AtomicUsize>,
            reenter_on_open: Arc<AtomicBool>,
            reenter_on_close: bool,
        }
        impl Driver for ReentrantDriver {
            fn provider(&self) -> &'static str {
                crate::agents_muse::PROVIDER_ID
            }
            fn name(&self) -> &'static str {
                "Scripted"
            }
            fn prefix(&self) -> &'static str {
                "scripted"
            }
            fn open(&self, _spec: &Spec) -> Result<Box<dyn Session>, Failure> {
                if self.reenter_on_open.swap(false, Ordering::SeqCst)
                    && let Some(b) = lock(&self.bridge_slot).as_ref().cloned()
                {
                    b.close_live_coding_sessions();
                }
                Ok(Box::new(ReentrantSession {
                    bridge_slot: Arc::clone(&self.bridge_slot),
                    ctx_hits: Arc::clone(&self.ctx_hits),
                    close_hits: Arc::clone(&self.close_hits),
                    turn_count: Arc::clone(&self.turn_count),
                    reenter_on_close: self.reenter_on_close,
                }))
            }
        }

        // (1) R25-P0-01: `LiveContext::context()` and `Session::close()` invoked via `rest_idle()`
        //     reentering `close_live_coding_sessions()` MUST complete within 5s (ZERO deadlock)!
        let bridge_slot = Arc::new(Mutex::new(None));
        let ctx_hits = Arc::new(AtomicUsize::new(0));
        let close_hits = Arc::new(AtomicUsize::new(0));
        let turn_count = Arc::new(AtomicUsize::new(0));
        let reenter_on_open = Arc::new(AtomicBool::new(false));
        let drv = Arc::new(ReentrantDriver {
            bridge_slot: Arc::clone(&bridge_slot),
            ctx_hits: Arc::clone(&ctx_hits),
            close_hits: Arc::clone(&close_hits),
            turn_count: Arc::clone(&turn_count),
            reenter_on_open: Arc::clone(&reenter_on_open),
            reenter_on_close: true,
        });
        let b = Arc::new(Bridge::new(vec![drv]));
        *lock(&bridge_slot) = Some(Arc::clone(&b));

        struct PlainSink;
        impl Sink for PlainSink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }
        assert_eq!(
            b.run(
                &model("default"),
                &coding(vec![user("seed")]),
                &options("r25-p0-01"),
                &mut PlainSink
            ),
            Ok(Step::Done)
        );
        let (tx_rest, rx_rest) = mpsc::channel();
        let b_rest = Arc::clone(&b);
        thread::spawn(move || {
            let n = b_rest.rest_idle(Duration::ZERO);
            let _ = tx_rest.send(n);
        });
        let rested = rx_rest
            .recv_timeout(Duration::from_secs(5))
            .expect("R25-P0-01: reentrant LiveContext::context() + Session::close() during rest_idle MUST NOT deadlock!");
        assert_eq!(rested, 1);
        assert!(ctx_hits.load(Ordering::SeqCst) >= 1);
        assert!(close_hits.load(Ordering::SeqCst) >= 1);

        // (2) R25-P0-01 + R26-P0-02: `Driver::open()` reentering `close_live_coding_sessions()`
        //     completes within 5s, returns `Err(Stop::Cancelled)`, closes the orphaned session
        //     unlocked, AND NEVER invokes `Session::send()` (send count unchanged)!
        reenter_on_open.store(true, Ordering::SeqCst);
        let prev_closes = close_hits.load(Ordering::SeqCst);
        let prev_sends = turn_count.load(Ordering::SeqCst);
        let (tx_open, rx_open) = mpsc::channel();
        let b_open = Arc::clone(&b);
        thread::spawn(move || {
            let res = b_open.run(
                &model("default"),
                &coding(vec![user("open reenter")]),
                &options("r25-p0-01-open"),
                &mut PlainSink,
            );
            let _ = tx_open.send(res);
        });
        let open_res = rx_open
            .recv_timeout(Duration::from_secs(5))
            .expect("R25-P0-01: reentrant Driver::open() MUST NOT deadlock!");
        assert_eq!(open_res, Err(Stop::Cancelled));
        assert!(
            close_hits.load(Ordering::SeqCst) > prev_closes,
            "R25-P0-01: orphaned session whose reservation was invalidated during Driver::open MUST be closed unlocked!"
        );
        assert_eq!(
            turn_count.load(Ordering::SeqCst),
            prev_sends,
            "R26-P0-02: invalidation during Driver::open() MUST abort BEFORE calling Session::send()!"
        );

        // (3) R25-P1-07: Concurrent same-key `Bridge::run` bumping `turn_revision` during
        //     Thread 1's unlocked `sink.text("\n\n")` continuation separator MUST stop Thread 1
        //     from overwriting the session with a competing continuation turn!
        let turn_seq2 = Arc::new(AtomicUsize::new(0));
        let ts2 = Arc::clone(&turn_seq2);
        let (b_cont2, _board_cont2) = bridge(ScriptedDriver::new(Arc::new(move |_, events, _| {
            ts2.fetch_add(1, Ordering::SeqCst);
            let _ = events.send(Event::Text("turn".to_owned()));
            let _ = events.send(done());
        })));
        let opts_c2 = options("r25-p1-07-det");
        assert_eq!(
            b_cont2.run(
                &model("default"),
                &coding(vec![user("first")]),
                &opts_c2,
                &mut PlainSink
            ),
            Ok(Step::Done)
        );
        // Simulate a finished turn carrying `turn.resumes = Some("bg finished")` so `Bridge::run`
        // runs `sink.text("\n\n")` in the `while matches!(step, Ok(Step::Done))` continuation loop!
        {
            let live_arc = lock(&b_cont2.live).values().next().cloned().unwrap();
            let mut live = lock(&live_arc);
            let fake_turn = Arc::new(Turn {
                state: Mutex::new(TurnState {
                    pieces: vec![Piece::Text("done-1".to_owned())],
                    finish: Some(Finish {
                        outcome: Outcome::Completed,
                        usage: llm::Usage::default(),
                    }),
                    ..TurnState::default()
                }),
                changed: Condvar::new(),
                control: Arc::new(NoopControl),
                prefix: "scripted",
                role: Role::Coding,
                permissions: Permissions::Ask,
                agent: "Scripted",
                workspace: PathBuf::from("."),
                abandoned: AtomicBool::new(false),
                later: AtomicBool::new(false),
                model: "scripted/default".to_owned(),
                windows: Arc::new(Mutex::new(BTreeMap::new())),
                context: None,
                context_generation: std::sync::atomic::AtomicU64::new(0),
                background: Book::default(),
                resumes: Mutex::new(Some("background done".to_owned())),
            });
            live.turn = Some(fake_turn);
            live.turn_revision = live.turn_revision.wrapping_add(1);
        }
        let turns_before = turn_seq2.load(Ordering::SeqCst);
        struct InterveningSink {
            bridge: Arc<Bridge>,
            intervened: bool,
        }
        impl Sink for InterveningSink {
            fn text(&mut self, delta: &str) -> Result<(), String> {
                if delta == "\n\n" && !self.intervened {
                    self.intervened = true;
                    // Simulate concurrent same-key run installing a new Turn on the reusable
                    // session (same `generation`, bumped `turn_revision`!) while Thread 1 is
                    // unlocked inside `sink.text("\n\n")`!
                    let live_arc = lock(&self.bridge.live).values().next().cloned().unwrap();
                    let mut live = lock(&live_arc);
                    live.turn_revision = live.turn_revision.wrapping_add(1);
                }
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }
        let mut isink = InterveningSink {
            bridge: Arc::clone(&b_cont2),
            intervened: false,
        };
        let cont_res = b_cont2.run(
            &model("default"),
            &coding(vec![user("first")]),
            &opts_c2,
            &mut isink,
        );
        assert_eq!(cont_res, Ok(Step::Done));
        assert!(
            isink.intervened,
            "precondition: must reach separator callback"
        );
        assert_eq!(
            turn_seq2.load(Ordering::SeqCst),
            turns_before,
            "R25-P1-07: intervening same-key turn_revision bump during separator MUST stop continuation from starting a competing turn!"
        );

        // (4) R25-P1-08: Finished tool remains observable via `has_finished_unobserved_call`
        //     EVEN while `handed == true` and `self.calls` does NOT yet hold the ID (`publishing_tools > 0`)!
        let (b_obs, _board_obs) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(done());
        })));
        let pub_turn = Arc::new(Turn {
            state: Mutex::new(TurnState {
                tools: vec![ToolState {
                    start: shell("t-pub-gap", "echo ok"),
                    output: "ok".to_owned(),
                    end: Some(ToolEnd {
                        id: "t-pub-gap".to_owned(),
                        output: "ok".to_owned(),
                        ..ToolEnd::default()
                    }),
                    handed: true,
                    published_id: Some("ag_t-pub-gap".to_owned()),
                }],
                publishing_tools: 1,
                ..TurnState::default()
            }),
            changed: Condvar::new(),
            control: Arc::new(NoopControl),
            prefix: "scripted",
            role: Role::Coding,
            permissions: Permissions::Ask,
            agent: "Scripted",
            workspace: PathBuf::from("."),
            abandoned: AtomicBool::new(false),
            later: AtomicBool::new(false),
            model: "scripted/default".to_owned(),
            windows: Arc::new(Mutex::new(BTreeMap::new())),
            context: None,
            context_generation: std::sync::atomic::AtomicU64::new(0),
            background: Book::default(),
            resumes: Mutex::new(None),
        });
        b_obs.track_turn("scripted|coding|r25-gap", Some(&pub_turn));
        assert!(
            b_obs.has_finished_unobserved_call(&BTreeSet::new()),
            "R25-P1-08: publishing_tools > 0 MUST keep finished tool observable before self.calls insert!"
        );
        lock(&pub_turn.state).publishing_tools = 0;
        assert!(
            !b_obs.has_finished_unobserved_call(&BTreeSet::new()),
            "R25-P1-08 negative control: once publishing_tools == 0 and absent from calls/in_flight, returns false!"
        );
    }

    #[test]
    fn r26_p0_01_p0_02_p1_10_p1_12_p2_03_hardening_regressions() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        struct NoopCtrl;
        impl Control for NoopCtrl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Err(Failure::new(FailureKind::Later, "later"))
            }
        }
        struct PlainSink;
        impl Sink for PlainSink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }

        // (1) R26-P0-01: Reentrant `Bridge::compact()` (calling `close_live_coding_sessions()`
        //     from `cancelled()` AND checking unlocked `Session::background()` handle caching)
        //     MUST complete within 5s with ZERO deadlock and MUST NOT call `Session::background()`
        //     under `Live`!
        struct BgCheckEnds;
        impl BackgroundEnds for BgCheckEnds {
            fn take(&self) -> Vec<ToolEnd> {
                Vec::new()
            }
        }
        struct CompactReenterSession {
            bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
            bg_calls: Arc<AtomicUsize>,
            close_calls: Arc<AtomicUsize>,
            compact_started_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            _keep_open: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
        }
        impl Session for CompactReenterSession {
            fn id(&self) -> String {
                "compact-sess".to_owned()
            }
            fn background(&self) -> Option<Arc<dyn BackgroundEnds>> {
                self.bg_calls.fetch_add(1, Ordering::SeqCst);
                // Prove `Live` is NOT held when `Session::background()` executes!
                if let Some(b) = lock(&self.bridge_slot).as_ref().cloned() {
                    let lives: Vec<_> = lock(&b.live).values().cloned().collect();
                    for live_arc in lives {
                        assert!(
                            live_arc.try_lock().is_ok(),
                            "R26-P0-01: Session::background() MUST NOT be called while Live mutex is held!"
                        );
                    }
                }
                Some(Arc::new(BgCheckEnds))
            }
            fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Event::Text("ok".to_owned()));
                let _ = tx.send(done());
                Ok(Running {
                    events: rx,
                    control: Arc::new(NoopCtrl),
                })
            }
            fn compact(&mut self, _: &str) -> Result<Option<Running>, Failure> {
                // Prove `Live` is NOT held when `Session::compact()` executes!
                if let Some(b) = lock(&self.bridge_slot).as_ref().cloned() {
                    let lives: Vec<_> = lock(&b.live).values().cloned().collect();
                    for live_arc in lives {
                        assert!(
                            live_arc.try_lock().is_ok(),
                            "R26-P0-01: Session::compact() MUST NOT execute under Live mutex!"
                        );
                    }
                }
                let (tx, rx) = mpsc::channel();
                *lock(&self._keep_open) = Some(tx);
                if let Some(ready) = lock(&self.compact_started_tx).take() {
                    let _ = ready.send(());
                }
                Ok(Some(Running {
                    events: rx,
                    control: Arc::new(NoopCtrl),
                }))
            }
            fn close(&mut self) {
                self.close_calls.fetch_add(1, Ordering::SeqCst);
            }
        }
        struct CompactDriver {
            bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
            bg_calls: Arc<AtomicUsize>,
            close_calls: Arc<AtomicUsize>,
            compact_started_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            keep_open: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
        }
        impl Driver for CompactDriver {
            fn provider(&self) -> &'static str {
                crate::agents_muse::PROVIDER_ID
            }
            fn name(&self) -> &'static str {
                "Scripted"
            }
            fn prefix(&self) -> &'static str {
                "scripted"
            }
            fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                Ok(Box::new(CompactReenterSession {
                    bridge_slot: Arc::clone(&self.bridge_slot),
                    bg_calls: Arc::clone(&self.bg_calls),
                    close_calls: Arc::clone(&self.close_calls),
                    compact_started_tx: Arc::clone(&self.compact_started_tx),
                    _keep_open: Arc::clone(&self.keep_open),
                }))
            }
        }
        let b_slot = Arc::new(Mutex::new(None));
        let bg_calls = Arc::new(AtomicUsize::new(0));
        let close_calls = Arc::new(AtomicUsize::new(0));
        let (c_start_tx, _c_start_rx) = mpsc::channel();
        let keep_open = Arc::new(Mutex::new(None));
        let mut b_cmp = Bridge::new(vec![Arc::new(CompactDriver {
            bridge_slot: Arc::clone(&b_slot),
            bg_calls: Arc::clone(&bg_calls),
            close_calls: Arc::clone(&close_calls),
            compact_started_tx: Arc::new(Mutex::new(Some(c_start_tx))),
            keep_open: Arc::clone(&keep_open),
        })]);
        b_cmp.interrupt_grace = Duration::from_millis(50);
        let b_cmp = Arc::new(b_cmp);
        *lock(&b_slot) = Some(Arc::clone(&b_cmp));
        assert_eq!(
            b_cmp.run(
                &model("default"),
                &coding(vec![user("seed")]),
                &options("r26-cmp"),
                &mut PlainSink
            ),
            Ok(Step::Done)
        );
        assert_eq!(
            bg_calls.load(Ordering::SeqCst),
            1,
            "R26-P0-01: background handle cached once during unlocked startup"
        );
        let (cmp_done_tx, cmp_done_rx) = mpsc::channel();
        let b_cmp_t = Arc::clone(&b_cmp);
        thread::spawn(move || {
            let b_cb = Arc::clone(&b_cmp_t);
            let res = b_cmp_t.compact(crate::agents_muse::PROVIDER_ID, "r26-cmp", "", &move || {
                b_cb.close_live_coding_sessions();
                true
            });
            let _ = cmp_done_tx.send(res);
        });
        let cmp_res = cmp_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("R26-P0-01: reentrant Bridge::compact() cancellation MUST NOT deadlock!");
        assert!(
            cmp_res.is_err(),
            "cancelled compaction must return Err, got: {cmp_res:?}"
        );
        assert!(
            close_calls.load(Ordering::SeqCst) >= 1,
            "invalidated/cancelled compaction session must be closed unlocked"
        );

        // (2) R26-P0-02: Concurrent same-key `Bridge::run` race observing `live.turn == None`
        //     while Runner A pauses inside `Driver::open()` MUST NOT steal or overwrite A's turn!
        let (open_entered_tx, open_entered_rx) = mpsc::channel::<()>();
        let (open_release_tx, open_release_rx) = mpsc::channel::<()>();
        let open_entered_tx = Arc::new(Mutex::new(Some(open_entered_tx)));
        let open_release_rx = Arc::new(Mutex::new(open_release_rx));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let send_calls = Arc::new(AtomicUsize::new(0));
        struct GatedOpenSession(Arc<AtomicUsize>);
        impl Session for GatedOpenSession {
            fn id(&self) -> String {
                "gated-sess".to_owned()
            }
            fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Event::Text("ok".to_owned()));
                let _ = tx.send(done());
                Ok(Running {
                    events: rx,
                    control: Arc::new(NoopCtrl),
                })
            }
            fn close(&mut self) {}
        }
        struct GatedOpenDriver {
            open_calls: Arc<AtomicUsize>,
            send_calls: Arc<AtomicUsize>,
            entered_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
            release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
        }
        impl Driver for GatedOpenDriver {
            fn provider(&self) -> &'static str {
                crate::agents_muse::PROVIDER_ID
            }
            fn name(&self) -> &'static str {
                "Scripted"
            }
            fn prefix(&self) -> &'static str {
                "scripted"
            }
            fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                if self.open_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    if let Some(tx) = lock(&self.entered_tx).take() {
                        let _ = tx.send(());
                    }
                    let _ = lock(&self.release_rx).recv_timeout(Duration::from_secs(5));
                }
                Ok(Box::new(GatedOpenSession(Arc::clone(&self.send_calls))))
            }
        }
        let b_race = Arc::new(Bridge::new(vec![Arc::new(GatedOpenDriver {
            open_calls: Arc::clone(&open_calls),
            send_calls: Arc::clone(&send_calls),
            entered_tx: open_entered_tx,
            release_rx: open_release_rx,
        })]));
        let (a_tx, a_rx) = mpsc::channel();
        let b_race_a = Arc::clone(&b_race);
        thread::spawn(move || {
            let r = b_race_a.run(
                &model("default"),
                &coding(vec![user("runner A")]),
                &options("r26-race"),
                &mut PlainSink,
            );
            let _ = a_tx.send(r);
        });
        open_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Runner A must enter Driver::open()");
        // Runner B tries same key while A holds the atomic startup reservation:
        // MUST fail fast (not steal or open a competing session)!
        let b_res = b_race.run(
            &model("default"),
            &coding(vec![user("runner B")]),
            &options("r26-race"),
            &mut PlainSink,
        );
        assert!(
            matches!(b_res, Err(Stop::Cancelled | Stop::Failed(_))),
            "R26-P0-02: Runner B MUST be rejected while Runner A holds startup reservation, got: {b_res:?}"
        );
        assert_eq!(
            open_calls.load(Ordering::SeqCst),
            1,
            "Runner B must not open a competing session"
        );
        let _ = open_release_tx.send(());
        let a_res = a_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Runner A must complete cleanly");
        assert_eq!(a_res, Ok(Step::Done));
        assert_eq!(send_calls.load(Ordering::SeqCst), 1);

        // (3) R26-P1-10: Colliding sanitized external tool IDs (`call:1` vs `call_1`) MUST get
        //     distinct bridge-local IDs, coexist in `bridge.calls`, and resolve to their exact
        //     individual outputs; AND `sink.tool()` failure rollback MUST keep finished tools
        //     observable across the entire rollback window!
        let (b_col, _) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(Event::ToolStarted(shell("call:1", "echo first")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "call:1".to_owned(),
                output: "OUT_COLON".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::ToolStarted(shell("call_1", "echo second")));
            let _ = events.send(Event::ToolFinished(ToolEnd {
                id: "call_1".to_owned(),
                output: "OUT_UNDER".to_owned(),
                ..ToolEnd::default()
            }));
            let _ = events.send(Event::Text("both tools done".to_owned()));
            let _ = events.send(done());
        })));
        struct CaptureToolIdsSink(Vec<String>);
        impl Sink for CaptureToolIdsSink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(
                &mut self,
                id: &str,
                _: &str,
                _: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                self.0.push(id.to_owned());
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }
        // R27-P2-06: Collect tool IDs across Step::Tools iterations of the SAME turn (never
        // assuming both asynchronous tools appear in one Step::Tools!) by feeding each observed
        // ToolResult back into `col_ctx` until `Step::Done`, then asserting distinct IDs + outputs.
        let mut cap = CaptureToolIdsSink(Vec::new());
        let mut results_by_id = BTreeMap::new();
        let col_opts = options("r26-col");
        let mut col_ctx = coding(vec![user("collide")]);
        let mut reached_done = false;
        for _ in 0..6 {
            let prev_len = cap.0.len();
            let step = b_col.run(&model("default"), &col_ctx, &col_opts, &mut cap);
            match step {
                Ok(Step::Tools) => {
                    for id in &cap.0[prev_len..] {
                        let res = b_col
                            .await_call(id, &agent::CancellationToken::new(), &no_update())
                            .expect("tool result");
                        col_ctx.messages.push(llm::Message::ToolResult(Box::new(
                            llm::ToolResultMessage {
                                role: "toolResult".to_owned(),
                                tool_call_id: id.clone(),
                                tool_name: "bash".to_owned(),
                                content: res.content.clone(),
                                details: res.details.clone(),
                                usage: None,
                                added_tool_names: Vec::new(),
                                is_error: false,
                                timestamp: 2,
                            },
                        )));
                        results_by_id.insert(id.clone(), res);
                    }
                }
                Ok(Step::Done) => {
                    reached_done = true;
                    break;
                }
                Err(e) => panic!("unexpected collision step error: {e:?}"),
            }
        }
        assert!(
            reached_done,
            "R28-P2-03: colliding tool-ID loop MUST reach Step::Done deterministically"
        );
        assert_eq!(cap.0.len(), 2);
        assert_ne!(
            cap.0[0], cap.0[1],
            "R26-P1-10: call:1 and call_1 MUST receive distinct bridge-local IDs: {:?}",
            cap.0
        );
        let tool_text = |res: &agent::ToolResult| -> String {
            res.content
                .iter()
                .filter_map(|c| match c {
                    llm::ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let t0 = tool_text(&results_by_id[&cap.0[0]]);
        let t1 = tool_text(&results_by_id[&cap.0[1]]);
        assert!(
            t0.contains("OUT_COLON"),
            "first call must correlate to call:1, got: {t0}"
        );
        assert!(
            t1.contains("OUT_UNDER"),
            "second call must correlate to call_1, got: {t1}"
        );

        let (b_err, _) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(done());
        })));
        let err_turn = Arc::new(Turn {
            state: Mutex::new(TurnState {
                pieces: vec![Piece::Tool(0)],
                tools: vec![ToolState {
                    start: shell("t-fail-rb", "echo boom"),
                    output: "boom".to_owned(),
                    end: Some(ToolEnd {
                        id: "t-fail-rb".to_owned(),
                        output: "boom".to_owned(),
                        ..ToolEnd::default()
                    }),
                    handed: false,
                    published_id: None,
                }],
                finish: Some(Finish {
                    outcome: Outcome::Completed,
                    usage: llm::Usage::default(),
                }),
                ..TurnState::default()
            }),
            changed: Condvar::new(),
            control: Arc::new(NoopCtrl),
            prefix: "scripted",
            role: Role::Coding,
            permissions: Permissions::Ask,
            agent: "Scripted",
            workspace: PathBuf::from("."),
            abandoned: AtomicBool::new(false),
            later: AtomicBool::new(false),
            model: "scripted/default".to_owned(),
            windows: Arc::new(Mutex::new(BTreeMap::new())),
            context: None,
            context_generation: std::sync::atomic::AtomicU64::new(0),
            background: Book::default(),
            resumes: Mutex::new(None),
        });
        b_err.track_turn("scripted|coding|r26-fail-rb", Some(&err_turn));
        struct FailToolObserveSink {
            bridge: Arc<Bridge>,
            turn: Arc<Turn>,
            observed_during_error: bool,
            pub_guard_active_during_error: bool,
        }
        impl Sink for FailToolObserveSink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                self.pub_guard_active_during_error = lock(&self.turn.state).publishing_tools > 0;
                self.observed_during_error =
                    self.bridge.has_finished_unobserved_call(&BTreeSet::new());
                Err("simulated sink.tool failure".to_owned())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }
        let mut fsink = FailToolObserveSink {
            bridge: Arc::clone(&b_err),
            turn: Arc::clone(&err_turn),
            observed_during_error: false,
            pub_guard_active_during_error: false,
        };
        let err_step = b_err.next_step(&err_turn, &agent::CancellationToken::new(), &mut fsink);
        assert!(matches!(err_step, Err(Stop::Failed(_))));
        assert!(
            fsink.pub_guard_active_during_error,
            "R26-P1-10: PublishingToolsGuard MUST remain active across sink.tool()!"
        );
        assert!(fsink.observed_during_error);
        assert!(
            lock(&b_err.calls).is_empty(),
            "R26-P1-10: failed sink.tool() must remove rolled-back call IDs from bridge.calls"
        );
        assert!(
            !lock(&err_turn.state).tools[0].handed
                && lock(&err_turn.state).tools[0].published_id.is_none()
                && lock(&err_turn.state).publishing_tools == 0,
            "R26-P1-10: failed sink.tool() rollback must restore handed=false, published_id=None, and drop PublishingToolsGuard"
        );
        assert!(
            b_err.has_finished_unobserved_call(&BTreeSet::new()),
            "R26-P1-10: after sink.tool failure rollback, finished unobserved tool MUST remain observable!"
        );

        // (4) R26-P1-12: Concurrent `remember_checked` writes preserve ALL entries without
        //     clobbering, AND corrupt existing JSON is preserved untouched while reporting error!
        let mem_dir =
            std::env::temp_dir().join(format!("goshcoder-r26-p1-12-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&mem_dir).unwrap();
        let mem_path = mem_dir.join("agent-sessions.json");
        let (b_mem, _) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
            let _ = events.send(done());
        })));
        b_mem.set_memory(Some(mem_path.clone()));
        let mut handles = Vec::new();
        for idx in 0..8usize {
            let b_t = Arc::clone(&b_mem);
            handles.push(thread::spawn(move || {
                b_t.remember_checked(
                    &format!("key-{idx}"),
                    &format!("agent-{idx}"),
                    idx + 1,
                    &format!("digest-{idx}"),
                    Permissions::Ask,
                    "srv",
                )
            }));
        }
        for h in handles {
            h.join()
                .expect("worker thread join")
                .expect("R26-P1-12: concurrent remember_checked must succeed");
        }
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&mem_path).unwrap()).unwrap();
        let saved_sessions = saved
            .get("sessions")
            .and_then(Value::as_object)
            .expect("sessions object");
        assert_eq!(
            saved_sessions.len(),
            8,
            "R26-P1-12: concurrent remember_checked MUST preserve all 8 entries without clobbering: {:?}",
            saved_sessions.keys().collect::<Vec<_>>()
        );
        // Corrupt file must be preserved untouched and return Err + last_memory_error!
        let corrupt_raw = "{corrupt-remembered-json";
        std::fs::write(&mem_path, corrupt_raw).unwrap();
        let corrupt_res = b_mem.remember_checked(
            "key-corrupt",
            "agent-corrupt",
            1,
            "",
            Permissions::Ask,
            "srv",
        );
        assert!(
            corrupt_res.is_err(),
            "R26-P1-12: corrupt remembered file MUST report error"
        );
        assert!(
            b_mem.last_memory_error().is_some(),
            "R26-P1-12: last_memory_error must capture persistence failure"
        );
        assert_eq!(
            std::fs::read_to_string(&mem_path).unwrap(),
            corrupt_raw,
            "R26-P1-12: corrupt existing remembered file MUST be preserved untouched!"
        );
        let _ = std::fs::remove_dir_all(&mem_dir);

        // (5) R26-P2-03: Delayed `DetachedLive::finish_unlocked()` from an earlier rested session
        //     MUST NOT overwrite a newer session's `SessionContext.fallback`!
        struct StaticLiveCtx(ContextUsage);
        impl LiveContext for StaticLiveCtx {
            fn context(&self) -> ContextUsage {
                self.0
            }
        }
        let ctx_arc = Arc::new(Mutex::new(SessionContext {
            model: String::new(),
            source: Some(Arc::new(StaticLiveCtx(ContextUsage {
                occupancy: ContextOccupancy::Measured(111),
                window: Some(1_000),
            }))),
            fallback: ContextUsage::default(),
            session_tokens: SessionTokens::default(),
            explicit_session_tokens: false,
            generation: 1,
        }));
        let old_detached = DetachedLive {
            session: None,
            rest_context: Some((
                Arc::clone(&ctx_arc),
                Some(Arc::new(StaticLiveCtx(ContextUsage {
                    occupancy: ContextOccupancy::Measured(111),
                    window: Some(1_000),
                }))),
                ContextUsage::default(),
                1,
            )),
            displaced_live_context: None,
            displaced_background_ends: None,
            displaced_turn: None,
            displaced_retained_turns: Vec::new(),
            quarantine_cleanup: None,
        };
        // Newer session replaces context generation (gen = 2) with newer fallback:
        {
            let mut c = lock(&ctx_arc);
            c.generation = 2;
            c.source = None;
            c.fallback = ContextUsage {
                occupancy: ContextOccupancy::Measured(999),
                window: Some(200_000),
            };
        }
        old_detached.finish_unlocked();
        let after = lock(&ctx_arc).fallback;
        assert_eq!(
            after.occupancy,
            ContextOccupancy::Measured(999),
            "R26-P2-03: stale detached rest snapshot MUST NOT overwrite newer session's fallback!"
        );
        assert_eq!(after.window, Some(200_000));
    }

    #[test]
    fn r27_p0_02_p1_02_p1_08_p2_02_p2_05_regressions() {
        use std::sync::atomic::AtomicUsize;

        struct R27NoopCtrl;
        impl Control for R27NoopCtrl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Err(Failure::new(FailureKind::Later, "later"))
            }
        }
        #[derive(Default)]
        struct R27Sink {
            tools: Vec<(String, String)>,
        }
        impl Sink for R27Sink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(
                &mut self,
                id: &str,
                name: &str,
                _: BTreeMap<String, Value>,
            ) -> Result<(), String> {
                self.tools.push((id.to_owned(), name.to_owned()));
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }

        // =====================================================================
        // (1) R27-P0-02: Image request where `Session::takes_images()` invalidates
        //     the session (for BOTH `true` and `false` return values) MUST return
        //     `Err(Stop::Cancelled)` with ZERO `send()` / `send_with()` dispatch!
        // =====================================================================
        for supports_images in [true, false] {
            let bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>> = Arc::new(Mutex::new(None));
            let send_hits = Arc::new(AtomicUsize::new(0));
            struct ImgInvalidateSession {
                bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
                send_hits: Arc<AtomicUsize>,
                supports_images: bool,
                invalidate_next: Arc<AtomicBool>,
            }
            impl Session for ImgInvalidateSession {
                fn id(&self) -> String {
                    "img-inv-sess".to_owned()
                }
                fn takes_images(&self) -> bool {
                    if self.invalidate_next.swap(false, Ordering::SeqCst)
                        && let Some(b) = lock(&self.bridge_slot).as_ref().cloned()
                    {
                        b.close_live_coding_sessions();
                    }
                    self.supports_images
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    self.send_hits.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    })
                }
                fn send_with(
                    &mut self,
                    _: &str,
                    _: &[llm::ImageContent],
                    _: &str,
                ) -> Result<Running, Failure> {
                    self.send_hits.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    })
                }
                fn close(&mut self) {}
            }
            struct ImgInvalidateDriver {
                bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
                send_hits: Arc<AtomicUsize>,
                supports_images: bool,
                invalidate_next: Arc<AtomicBool>,
            }
            impl Driver for ImgInvalidateDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "ImgInv"
                }
                fn prefix(&self) -> &'static str {
                    "imginv"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(ImgInvalidateSession {
                        bridge_slot: Arc::clone(&self.bridge_slot),
                        send_hits: Arc::clone(&self.send_hits),
                        supports_images: self.supports_images,
                        invalidate_next: Arc::clone(&self.invalidate_next),
                    }))
                }
            }
            let invalidate_next = Arc::new(AtomicBool::new(true));
            let drv: Arc<dyn Driver> = Arc::new(ImgInvalidateDriver {
                bridge_slot: Arc::clone(&bridge_slot),
                send_hits: Arc::clone(&send_hits),
                supports_images,
                invalidate_next,
            });
            let b_img = Arc::new(Bridge::new(vec![drv]));
            *lock(&bridge_slot) = Some(Arc::clone(&b_img));
            let mut img_u = llm::UserMessage::text("check image", 1);
            img_u.content = llm::UserContent::Blocks(vec![
                llm::ContentBlock::Text(llm::TextContent {
                    text: "check image".to_owned(),
                    text_signature: String::new(),
                }),
                llm::ContentBlock::Image(llm::ImageContent {
                    data: "AAAA".to_owned(),
                    mime_type: "image/png".to_owned(),
                }),
            ]);
            let img_msg = llm::Message::User(img_u);
            let ctx = coding(vec![img_msg]);
            let opts = options(&format!("r27-img-{supports_images}"));
            let mut sink = R27Sink::default();
            let res = b_img.run(&model("default"), &ctx, &opts, &mut sink);
            assert!(
                matches!(res, Err(Stop::Cancelled)),
                "R27-P0-02 (supports_images={supports_images}): invalidation inside takes_images() MUST cancel BEFORE dispatch: {res:?}"
            );
            assert_eq!(
                send_hits.load(Ordering::SeqCst),
                0,
                "R27-P0-02 (supports_images={supports_images}): send()/send_with() MUST NOT execute after takes_images() invalidation!"
            );
        }

        // =====================================================================
        // (2) R27-P1-02: Finished drained turn left installed + concurrent
        //     `Bridge::compact()` paused inside `Session::compact()` + competing
        //     same-key `Bridge::run()` -> competing runner MUST return Cancelled
        //     WITHOUT modifying `live.turn` or `turn_revision`, compaction finishes
        //     cleanly, and subsequent `Bridge::run()` succeeds (no stranded `starting`)!
        // =====================================================================
        {
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            struct CompactRaceSession {
                entered_tx: Mutex<Option<mpsc::Sender<()>>>,
                release_rx: Mutex<Option<mpsc::Receiver<()>>>,
                send_calls: Arc<AtomicUsize>,
            }
            impl Session for CompactRaceSession {
                fn id(&self) -> String {
                    "compact-race-sess".to_owned()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    self.send_calls.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::ToolStarted(shell("t-race", "echo hi")));
                    let _ = tx.send(Event::ToolFinished(ToolEnd {
                        id: "t-race".to_owned(),
                        output: "hi".to_owned(),
                        ..ToolEnd::default()
                    }));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    })
                }
                fn compact(&mut self, _: &str) -> Result<Option<Running>, Failure> {
                    if let Some(tx) = lock(&self.entered_tx).take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = lock(&self.release_rx).take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::Text("compacted ok".to_owned()));
                    let _ = tx.send(done());
                    Ok(Some(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    }))
                }
                fn close(&mut self) {}
            }
            struct CompactRaceDriver {
                entered_tx: Mutex<Option<mpsc::Sender<()>>>,
                release_rx: Mutex<Option<mpsc::Receiver<()>>>,
                send_calls: Arc<AtomicUsize>,
            }
            impl Driver for CompactRaceDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "CompactRace"
                }
                fn prefix(&self) -> &'static str {
                    "crace"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(CompactRaceSession {
                        entered_tx: Mutex::new(lock(&self.entered_tx).take()),
                        release_rx: Mutex::new(lock(&self.release_rx).take()),
                        send_calls: Arc::clone(&self.send_calls),
                    }))
                }
            }
            let send_calls = Arc::new(AtomicUsize::new(0));
            let drv: Arc<dyn Driver> = Arc::new(CompactRaceDriver {
                entered_tx: Mutex::new(Some(entered_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                send_calls: Arc::clone(&send_calls),
            });
            let b_cr = Arc::new(Bridge::new(vec![drv]));
            let opts = options("r27-compact-race");
            // Step 1: Run a tool-producing turn and observe its tool so the finished drained turn
            // remains installed in `live.turn`!
            let mut sink1 = R27Sink::default();
            let step1 = b_cr
                .run(
                    &model("default"),
                    &coding(vec![user("first")]),
                    &opts,
                    &mut sink1,
                )
                .expect("first step");
            assert_eq!(step1, Step::Tools);
            assert_eq!(sink1.tools.len(), 1);
            let _ = b_cr
                .await_call(
                    &sink1.tools[0].0,
                    &agent::CancellationToken::new(),
                    &no_update(),
                )
                .expect("await tool");
            // Wait briefly for the event pump to mark `finish` on the installed turn.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let done_yet = lock(&b_cr.live)
                    .values()
                    .next()
                    .and_then(|l| lock(l).turn.clone())
                    .is_some_and(|t| lock(&t.state).finish.is_some());
                if done_yet {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            // Start compaction in worker thread; it pauses inside `Session::compact()`.
            let b_cmp = Arc::clone(&b_cr);
            let cmp_handle = thread::spawn(move || {
                b_cmp.compact(
                    crate::agents_muse::PROVIDER_ID,
                    "r27-compact-race",
                    "trim",
                    &|| false,
                )
            });
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("compact must enter Session::compact()");

            // While compaction holds `starting == true` with the finished drained turn still in
            // `live.turn`, invoke a competing same-key `Bridge::run()`.
            let mut sink_competing = R27Sink::default();
            let competing_res = b_cr.run(
                &model("default"),
                &coding(vec![user("competing")]),
                &opts,
                &mut sink_competing,
            );
            assert!(
                matches!(competing_res, Err(Stop::Cancelled)),
                "R27-P1-02: competing run during active compact MUST return Cancelled immediately: {competing_res:?}"
            );

            // Release compaction: MUST complete cleanly and clear `starting`!
            let _ = release_tx.send(());
            let cmp_res = cmp_handle.join().expect("compact thread join");
            assert!(
                cmp_res.is_ok(),
                "R27-P1-02: compact MUST succeed (competing run must NOT have bumped turn_revision): {cmp_res:?}"
            );

            // Subsequent same-key run MUST succeed (proving `starting` is NOT stranded!).
            let mut sink_after = R27Sink::default();
            let after_res = b_cr.run(
                &model("default"),
                &coding(vec![user("after compact")]),
                &opts,
                &mut sink_after,
            );
            assert!(
                after_res.is_ok(),
                "R27-P1-02: subsequent same-key run MUST succeed after compaction (no stranded starting): {after_res:?}"
            );
        }

        // =====================================================================
        // (3) R27-P1-08: Public `Bridge::run()` failing in `sink.tool()` on
        //     BOTH item 0 (complete batch failure) AND item 1 (partial batch
        //     failure) MUST retain finished unobserved call observability AFTER
        //     `Bridge::run()` returns `Err(Stop::Failed(_))`, and clear cleanly
        //     on `close_live_coding_sessions()`!
        // =====================================================================
        for fail_on_idx in [0usize, 1usize] {
            let (b_obs, _) = bridge(ScriptedDriver::new(Arc::new(|_, events, _| {
                let _ = events.send(Event::ToolStarted(shell("t-obs-0", "echo 0")));
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: "t-obs-0".to_owned(),
                    output: "zero".to_owned(),
                    ..ToolEnd::default()
                }));
                let _ = events.send(Event::ToolStarted(shell("t-obs-1", "echo 1")));
                let _ = events.send(Event::ToolFinished(ToolEnd {
                    id: "t-obs-1".to_owned(),
                    output: "one".to_owned(),
                    ..ToolEnd::default()
                }));
                let _ = events.send(done());
            })));
            struct FailAtIdxSink {
                fail_at: usize,
                seen: usize,
            }
            impl Sink for FailAtIdxSink {
                fn text(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn thinking(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn tool(
                    &mut self,
                    _: &str,
                    _: &str,
                    _: BTreeMap<String, Value>,
                ) -> Result<(), String> {
                    let cur = self.seen;
                    self.seen += 1;
                    if cur == self.fail_at {
                        Err(format!("injected sink.tool failure at index {cur}"))
                    } else {
                        Ok(())
                    }
                }
                fn usage(&mut self, _: llm::Usage) {}
            }
            let opts = options(&format!("r27-obs-{fail_on_idx}"));
            let ctx = coding(vec![user("run two tools")]);
            let mut fsink = FailAtIdxSink {
                fail_at: fail_on_idx,
                seen: 0,
            };
            let mut got_err = false;
            for _ in 0..4 {
                match b_obs.run(&model("default"), &ctx, &opts, &mut fsink) {
                    Ok(Step::Tools) => continue,
                    Ok(Step::Done) => break,
                    Err(Stop::Failed(_)) => {
                        got_err = true;
                        break;
                    }
                    Err(other) => panic!("unexpected stop: {other:?}"),
                }
            }
            assert!(
                got_err,
                "R27-P1-08 (fail_on_idx={fail_on_idx}): Bridge::run() must return Err(Stop::Failed)"
            );
            assert!(
                b_obs.has_finished_unobserved_call(&BTreeSet::new()),
                "R27-P1-08 (fail_on_idx={fail_on_idx}): finished unobserved tool MUST remain observable via has_finished_unobserved_call() AFTER public Bridge::run() fails!"
            );
            b_obs.close_live_coding_sessions();
            assert!(
                !b_obs.has_finished_unobserved_call(&BTreeSet::new()),
                "R27-P1-08 (fail_on_idx={fail_on_idx}): closing live coding sessions must clear retained unobserved evidence"
            );
        }

        // =====================================================================
        // (4) R27-P2-02: Late `Event::Context` / `Event::SessionTokens` on an
        //     abandoned turn after a newer session bumped `SessionContext.generation`
        //     MUST NOT overwrite the newer session's context!
        // =====================================================================
        {
            let shared_ctx = Arc::new(Mutex::new(SessionContext {
                model: "newer".to_owned(),
                source: None,
                fallback: ContextUsage {
                    occupancy: ContextOccupancy::Measured(777),
                    window: Some(128_000),
                },
                session_tokens: SessionTokens {
                    input: 500,
                    output: 250,
                    ..SessionTokens::default()
                },
                explicit_session_tokens: true,
                generation: 2,
            }));
            let old_turn = Turn {
                state: Mutex::new(TurnState::default()),
                changed: Condvar::new(),
                control: Arc::new(R27NoopCtrl),
                prefix: "scripted",
                role: Role::Coding,
                permissions: Permissions::Ask,
                agent: "Scripted",
                workspace: PathBuf::from("."),
                abandoned: AtomicBool::new(false),
                later: AtomicBool::new(false),
                model: "old".to_owned(),
                windows: Arc::new(Mutex::new(BTreeMap::new())),
                context: Some(Arc::clone(&shared_ctx)),
                context_generation: std::sync::atomic::AtomicU64::new(1), // Stale generation 1!
                background: Book::default(),
                resumes: Mutex::new(None),
            };
            old_turn.apply(Event::Window(4_096));
            old_turn.apply(Event::Context(ContextUsage {
                occupancy: ContextOccupancy::Measured(12),
                window: Some(4_096),
            }));
            old_turn.apply(Event::SessionTokens(SessionTokens {
                input: 1,
                output: 1,
                ..SessionTokens::default()
            }));
            let guard = lock(&shared_ctx);
            assert_eq!(
                guard.fallback.occupancy,
                ContextOccupancy::Measured(777),
                "R27-P2-02: stale generation turn Event::Context MUST NOT overwrite newer session!"
            );
            assert_eq!(guard.fallback.window, Some(128_000));
            assert_eq!(
                guard.session_tokens.input, 500,
                "R27-P2-02: stale generation turn Event::SessionTokens MUST NOT overwrite newer session!"
            );
        }

        // =====================================================================
        // (5) R27-P2-05: Continuous event traffic during `Bridge::compact()`
        //     while `cancelled()` becomes true MUST still cancel within < 2s!
        // =====================================================================
        {
            let stop_spam = Arc::new(AtomicBool::new(false));
            let stop_spam_drv = Arc::clone(&stop_spam);
            struct FloodCompactSession {
                stop_spam: Arc<AtomicBool>,
            }
            impl Session for FloodCompactSession {
                fn id(&self) -> String {
                    "flood-compact-sess".to_owned()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    })
                }
                fn compact(&mut self, _: &str) -> Result<Option<Running>, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let stop = Arc::clone(&self.stop_spam);
                    thread::spawn(move || {
                        while !stop.load(Ordering::Acquire) {
                            if tx.send(Event::Text("x".to_owned())).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                    });
                    Ok(Some(Running {
                        events: rx,
                        control: Arc::new(R27NoopCtrl),
                    }))
                }
                fn close(&mut self) {}
            }
            struct FloodCompactDriver {
                stop_spam: Arc<AtomicBool>,
            }
            impl Driver for FloodCompactDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "FloodCompact"
                }
                fn prefix(&self) -> &'static str {
                    "fcmp"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(FloodCompactSession {
                        stop_spam: Arc::clone(&self.stop_spam),
                    }))
                }
            }
            let mut b_fc_raw = Bridge::new(vec![Arc::new(FloodCompactDriver {
                stop_spam: stop_spam_drv,
            })]);
            b_fc_raw.interrupt_grace = Duration::from_millis(80);
            let b_fc = Arc::new(b_fc_raw);
            let opts = options("r27-flood-compact");
            let mut s0 = R27Sink::default();
            let _ = b_fc
                .run(
                    &model("default"),
                    &coding(vec![user("seed")]),
                    &opts,
                    &mut s0,
                )
                .expect("open session");
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_setter = Arc::clone(&cancel_flag);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(40));
                cancel_setter.store(true, Ordering::Release);
            });
            let (done_tx, done_rx) = mpsc::channel();
            let b_fc_run = Arc::clone(&b_fc);
            let cf_run = Arc::clone(&cancel_flag);
            thread::spawn(move || {
                let r = b_fc_run.compact(
                    crate::agents_muse::PROVIDER_ID,
                    "r27-flood-compact",
                    "trim",
                    &|| cf_run.load(Ordering::Acquire),
                );
                let _ = done_tx.send(r);
            });
            let r = done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("R27-P2-05: Bridge::compact() MUST cancel promptly even under continuous event traffic!");
            stop_spam.store(true, Ordering::Release);
            assert!(
                r.is_err(),
                "R27-P2-05: cancelled compact under continuous event stream must return Err: {r:?}"
            );
        }
    }

    #[test]
    fn r28_p1_09_p1_10_p2_01_p2_02_regressions() {
        use std::sync::atomic::AtomicUsize;
        struct R28NoopCtrl;
        impl Control for R28NoopCtrl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Ok(())
            }
        }
        #[derive(Default)]
        struct R28Sink;
        impl Sink for R28Sink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }

        // =====================================================================
        // (1) R28-P1-09 + R28-P2-02: Tool started (unfinished) when `sink.tool()`
        //     fails -> public `Bridge::run()` returns `Err(Stop::Failed(_))` ->
        //     `ToolFinished` + `Finished` arrive AFTER return ->
        //     `has_finished_unobserved_call()` MUST observe it, and `close_all()`
        //     MUST clear the retained unobserved turn cleanly!
        // =====================================================================
        {
            let (sender_tx, sender_rx) = mpsc::channel::<mpsc::Sender<Event>>();
            let sender_tx = Arc::new(Mutex::new(Some(sender_tx)));
            let (b_late, _) = bridge(ScriptedDriver::new(Arc::new(move |_, events, _| {
                let _ = events.send(Event::ToolStarted(shell("t-late-r28", "echo late")));
                if let Some(ch) = lock(&sender_tx).take() {
                    let _ = ch.send(events.clone());
                }
            })));
            struct FailFirstToolSink;
            impl Sink for FailFirstToolSink {
                fn text(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn thinking(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn tool(
                    &mut self,
                    _: &str,
                    _: &str,
                    _: BTreeMap<String, Value>,
                ) -> Result<(), String> {
                    Err("injected fail on unfinished tool start".to_owned())
                }
                fn usage(&mut self, _: llm::Usage) {}
            }
            let opts = options("r28-p1-09-late-tool");
            let ctx = coding(vec![user("run late finishing tool")]);
            let mut fsink = FailFirstToolSink;
            let run_res = b_late.run(&model("default"), &ctx, &opts, &mut fsink);
            assert!(
                matches!(run_res, Err(Stop::Failed(_))),
                "R28-P1-09: Bridge::run() must return Err(Stop::Failed) on sink.tool failure: {run_res:?}"
            );
            let late_tx = sender_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("driver must pass event sender");
            // Deliver ToolFinished + Finished strictly AFTER Bridge::run() already returned!
            late_tx
                .send(Event::ToolFinished(ToolEnd {
                    id: "t-late-r28".to_owned(),
                    output: "completed late".to_owned(),
                    ..ToolEnd::default()
                }))
                .expect("send late ToolFinished");
            late_tx.send(done()).expect("send late Finished");
            drop(late_tx);

            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut observed = false;
            while std::time::Instant::now() < deadline {
                if b_late.has_finished_unobserved_call(&BTreeSet::new()) {
                    observed = true;
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                observed,
                "R28-P1-09: tool finishing AFTER Bridge::run() returned Err(Stop::Failed) MUST remain observable via has_finished_unobserved_call()!"
            );
            // R28-P2-02: `close_all()` MUST clear `retained_unobserved_turns` too!
            b_late.close_all();
            assert!(
                !b_late.has_finished_unobserved_call(&BTreeSet::new()),
                "R28-P2-02: close_all() MUST clear retained_unobserved_turns!"
            );
        }

        // =====================================================================
        // (2) R28-P1-10: Steering non-`Later` failure invoking `driver.name()`
        //     which calls `bridge.close_live_coding_sessions()` MUST complete
        //     within 5s with ZERO same-thread `Live` mutex deadlock!
        // =====================================================================
        {
            struct FailSteerCtrl;
            impl Control for FailSteerCtrl {
                fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                    Ok(())
                }
                fn interrupt(&self) -> Result<(), Failure> {
                    Ok(())
                }
                fn steer(&self, _: &str) -> Result<(), Failure> {
                    Err(Failure::other("non-later steering error"))
                }
            }
            struct SteerHoldSession {
                held_tx: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
            }
            impl Session for SteerHoldSession {
                fn id(&self) -> String {
                    "r28-steer-sess".to_owned()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::ToolStarted(shell("t-hold", "echo hold")));
                    *lock(&self.held_tx) = Some(tx);
                    Ok(Running {
                        events: rx,
                        control: Arc::new(FailSteerCtrl),
                    })
                }
                fn close(&mut self) {}
            }
            struct SteerCloseOnNameDriver {
                bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
                arm_close: Arc<AtomicBool>,
                name_close_hits: Arc<AtomicUsize>,
                held_tx: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
            }
            impl Driver for SteerCloseOnNameDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    if self.arm_close.load(Ordering::Acquire) {
                        self.name_close_hits.fetch_add(1, Ordering::SeqCst);
                        if let Some(b) = lock(&self.bridge_slot).clone() {
                            b.close_live_coding_sessions();
                        }
                    }
                    "SteerCloseDriver"
                }
                fn prefix(&self) -> &'static str {
                    "scdrv"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(SteerHoldSession {
                        held_tx: Arc::clone(&self.held_tx),
                    }))
                }
            }
            let bridge_slot = Arc::new(Mutex::new(None));
            let arm_close = Arc::new(AtomicBool::new(false));
            let name_close_hits = Arc::new(AtomicUsize::new(0));
            let held_tx = Arc::new(Mutex::new(None));
            let b_steer = Arc::new(Bridge::new(vec![Arc::new(SteerCloseOnNameDriver {
                bridge_slot: Arc::clone(&bridge_slot),
                arm_close: Arc::clone(&arm_close),
                name_close_hits: Arc::clone(&name_close_hits),
                held_tx: Arc::clone(&held_tx),
            })]));
            *lock(&bridge_slot) = Some(Arc::clone(&b_steer));

            let opts = options("r28-p1-10-steer");
            let mut s1 = R28Sink;
            let step1 = b_steer
                .run(
                    &model("default"),
                    &coding(vec![user("first message")]),
                    &opts,
                    &mut s1,
                )
                .expect("turn 1 yields Step::Tools while unfinished");
            assert!(matches!(step1, Step::Tools));

            // Arm driver.name() to re-enter `bridge.close_live_coding_sessions()` and trigger
            // steering with a second plain-text user message!
            arm_close.store(true, Ordering::Release);
            let (done_tx, done_rx) = mpsc::channel();
            let b_run = Arc::clone(&b_steer);
            let held_for_end = Arc::clone(&held_tx);
            thread::spawn(move || {
                // Close held sender shortly after so turn finishes once steer notice is emitted.
                let held_fin = Arc::clone(&held_for_end);
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(60));
                    if let Some(tx) = lock(&held_fin).take() {
                        let _ = tx.send(done());
                    }
                });
                let mut s2 = R28Sink;
                let res = b_run.run(
                    &model("default"),
                    &coding(vec![user("first message"), user("steer plain text")]),
                    &opts,
                    &mut s2,
                );
                let _ = done_tx.send(res);
            });
            let _res = done_rx.recv_timeout(Duration::from_secs(5)).expect(
                "R28-P1-10: steering error calling driver.name() -> close_live_coding_sessions() MUST NOT deadlock `Live`!",
            );
            assert!(
                name_close_hits.load(Ordering::SeqCst) >= 1,
                "R28-P1-10: driver.name() callback must have executed on steering failure"
            );
            arm_close.store(false, Ordering::Release);
            *lock(&bridge_slot) = None;
        }

        // =====================================================================
        // (3) R28-P2-01: Stale-generation `Event::Finished` with
        //     `explicit_session_tokens = false` AND `Event::Window` MUST NOT
        //     increment newer session's cumulative usage or overwrite `windows`!
        // =====================================================================
        {
            let shared_ctx = Arc::new(Mutex::new(SessionContext {
                model: "newer".to_owned(),
                source: None,
                fallback: ContextUsage {
                    occupancy: ContextOccupancy::Measured(777),
                    window: Some(128_000),
                },
                session_tokens: SessionTokens {
                    input: 500,
                    output: 250,
                    ..SessionTokens::default()
                },
                explicit_session_tokens: false,
                generation: 2,
            }));
            let shared_windows = Arc::new(Mutex::new(BTreeMap::new()));
            let old_turn = Turn {
                state: Mutex::new(TurnState::default()),
                changed: Condvar::new(),
                control: Arc::new(R28NoopCtrl),
                prefix: "scripted",
                role: Role::Coding,
                permissions: Permissions::Ask,
                agent: "Scripted",
                workspace: PathBuf::from("."),
                abandoned: AtomicBool::new(false),
                later: AtomicBool::new(false),
                model: "old-model".to_owned(),
                windows: Arc::clone(&shared_windows),
                context: Some(Arc::clone(&shared_ctx)),
                context_generation: std::sync::atomic::AtomicU64::new(1), // Stale generation 1!
                background: Book::default(),
                resumes: Mutex::new(None),
            };
            old_turn.apply(Event::Window(4_096));
            old_turn.apply(Event::Context(ContextUsage {
                occupancy: ContextOccupancy::Measured(12),
                window: Some(4_096),
            }));
            old_turn.apply(Event::Finished(Finish {
                outcome: Outcome::Completed,
                usage: llm::Usage {
                    input: 99,
                    output: 88,
                    ..llm::Usage::default()
                },
            }));
            let ctx_g = lock(&shared_ctx);
            assert_eq!(
                ctx_g.session_tokens.input, 500,
                "R28-P2-01: stale-generation Event::Finished MUST NOT increment newer session input tokens!"
            );
            assert_eq!(
                ctx_g.session_tokens.output, 250,
                "R28-P2-01: stale-generation Event::Finished MUST NOT increment newer session output tokens!"
            );
            assert!(
                !lock(&shared_windows).contains_key("old-model"),
                "R28-P2-01: stale-generation Event::Window MUST NOT write into shared model window cache!"
            );
        }
    }

    /// Round 29 regressions:
    /// - R29-P1-08: Starting a 2nd turn on the same `(provider, role, session)` key MUST NOT
    ///   evict an earlier unfinished failed turn from `retained_unobserved_turns`!
    /// - R29-P1-03: `detach_and_quarantine_coding_sessions()` removes remembered session keys and
    ///   persists `quarantinedIds` so a mutated external conversation is NEVER silently resumed
    ///   (neither in-process nor after restart!).
    /// - R29-P0-03B + R29-P2-02: `handles_provider()` uses construction-time cached provider IDs
    ///   (never invoking armed `driver.provider()`), AND `driver.provider()` in billing runs
    ///   outside bridge billing locks (zero deadlock on reentrant `set_billing`!).
    /// - R29-P2-01 + R29-P2-02: Atomic generation validation + `self.windows` publication in BOTH
    ///   `Bridge::compact()` loop and concurrent `Turn::apply()` under mid-validation generation bump!
    #[test]
    fn r29_p1_03_p1_08_p2_01_p2_02_regressions() {
        use std::sync::atomic::AtomicUsize;

        struct R29NoopCtrl;
        impl Control for R29NoopCtrl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Ok(())
            }
        }
        struct R29Sink;
        impl Sink for R29Sink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }
        struct R29FailToolSink;
        impl Sink for R29FailToolSink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Err("injected tool sink failure".to_owned())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }

        // =====================================================================
        // (1) R29-P1-08: Starting a 2nd turn on the same `(provider, role, session)`
        //     key MUST NOT remove an earlier unfinished failed turn from observation!
        // =====================================================================
        {
            struct MultiTurnSession {
                senders: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
                turn_count: Arc<AtomicUsize>,
            }
            impl Session for MultiTurnSession {
                fn id(&self) -> String {
                    "r29-multi-ext".to_owned()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let idx = self.turn_count.fetch_add(1, Ordering::SeqCst);
                    if idx == 0 {
                        // Turn 1: emit ToolStarted (not yet finished); sink will fail!
                        let _ = tx.send(Event::ToolStarted(shell("t1-late-tool", "cargo test")));
                    } else {
                        // Turn 2: emit its own unfinished tool so it registers and yields cleanly!
                        let _ = tx.send(Event::ToolStarted(shell("t2-active-tool", "echo hi")));
                    }
                    lock(&self.senders).push(tx);
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R29NoopCtrl),
                    })
                }
                fn close(&mut self) {}
            }
            struct MultiTurnDriver {
                senders: Arc<Mutex<Vec<mpsc::Sender<Event>>>>,
                turn_count: Arc<AtomicUsize>,
            }
            impl Driver for MultiTurnDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "Scripted"
                }
                fn prefix(&self) -> &'static str {
                    "scripted"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(MultiTurnSession {
                        senders: Arc::clone(&self.senders),
                        turn_count: Arc::clone(&self.turn_count),
                    }))
                }
            }
            let senders = Arc::new(Mutex::new(Vec::new()));
            let turn_count = Arc::new(AtomicUsize::new(0));
            let bridge = Bridge::new(vec![Arc::new(MultiTurnDriver {
                senders: Arc::clone(&senders),
                turn_count: Arc::clone(&turn_count),
            })]);
            let opts = options("sess-r29-p1-08");
            // Turn 1 fails inside `sink.tool()` while its tool is still unfinished -> retained!
            let mut fail_sink = R29FailToolSink;
            let err1 = bridge.run(
                &model("default"),
                &coding(vec![user("turn 1 prompt")]),
                &opts,
                &mut fail_sink,
            );
            assert!(
                matches!(err1, Err(Stop::Failed(_))),
                "turn 1 must fail in sink.tool(), got {err1:?}"
            );
            // Start Turn 2 on the EXACT SAME `(provider, role, session_id)` key!
            let mut ok_sink = R29Sink;
            let step2 = bridge
                .run(
                    &model("default"),
                    &coding(vec![user("turn 1 prompt"), user("turn 2 prompt")]),
                    &opts,
                    &mut ok_sink,
                )
                .expect("turn 2 registers and yields Step::Tools");
            assert!(matches!(step2, Step::Tools));
            assert_eq!(turn_count.load(Ordering::SeqCst), 2);
            // Now deliver Turn 1's late ToolFinished while Turn 2 is active on the SAME key!
            let tx1 = lock(&senders)[0].clone();
            tx1.send(Event::ToolFinished(ToolEnd {
                id: "t1-late-tool".to_owned(),
                output: "late result from turn 1".to_owned(),
                ..ToolEnd::default()
            }))
            .unwrap();
            let mut observed = false;
            for _ in 0..80 {
                if bridge.has_finished_unobserved_call(&BTreeSet::new()) {
                    observed = true;
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                observed,
                "R29-P1-08: starting a 2nd turn on the same key MUST NOT evict Turn 1's late ToolFinished observability!"
            );
            // Cleanup: finish senders and close_all()
            for tx in lock(&senders).drain(..) {
                let _ = tx.send(done());
            }
            bridge.close_all();
            assert!(!bridge.has_finished_unobserved_call(&BTreeSet::new()));
        }

        // =====================================================================
        // (2) R29-P1-03: `detach_and_quarantine_coding_sessions()` removes
        //     remembered keys AND durably quarantines the mutated external ID
        //     across both same-process reuse AND fresh Bridge restart!
        // =====================================================================
        {
            let tmp = std::env::temp_dir().join(format!(
                "goshcoder-r29-p1-03-quarantine-{}",
                uuid::Uuid::now_v7()
            ));
            let _ = fs::create_dir_all(&tmp);
            let mem_path = tmp.join("agent-sessions.json");
            struct ResumeTrackSession {
                ext_id: String,
            }
            impl Session for ResumeTrackSession {
                fn id(&self) -> String {
                    self.ext_id.clone()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::Text("ok".to_owned()));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R29NoopCtrl),
                    })
                }
                fn close(&mut self) {}
            }
            struct ResumeTrackDriver {
                seen_resumes: Arc<Mutex<Vec<Option<String>>>>,
                next_id: Arc<AtomicUsize>,
            }
            impl Driver for ResumeTrackDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "Scripted"
                }
                fn prefix(&self) -> &'static str {
                    "scripted"
                }
                fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
                    lock(&self.seen_resumes).push(spec.resume.clone());
                    let n = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(Box::new(ResumeTrackSession {
                        ext_id: format!("ext-mutated-r29-{n}"),
                    }))
                }
            }
            let seen_resumes = Arc::new(Mutex::new(Vec::new()));
            let next_id = Arc::new(AtomicUsize::new(0));
            let drv = Arc::new(ResumeTrackDriver {
                seen_resumes: Arc::clone(&seen_resumes),
                next_id: Arc::clone(&next_id),
            });
            let bridge = Bridge::new(vec![Arc::clone(&drv) as Arc<dyn Driver>]);
            bridge.set_memory(Some(mem_path.clone()));
            let opts = options("sess-r29-quarantine");
            let mut sink = R29Sink;
            let _ = bridge
                .run(
                    &model("default"),
                    &coding(vec![user("initial turn")]),
                    &opts,
                    &mut sink,
                )
                .expect("turn 1 succeeds");
            let saved_before = fs::read_to_string(&mem_path).expect("memory file created");
            assert!(
                saved_before.contains("ext-mutated-r29-1"),
                "expected remembered external session ID before quarantine"
            );

            // Quarantine mutated coding session and run unlocked cleanup:
            let (detached, q_ids) =
                bridge.detach_and_quarantine_coding_sessions(Some("sess-r29-quarantine"));
            assert!(
                q_ids.iter().any(|id| id == "ext-mutated-r29-1"),
                "expected extracted quarantined ID"
            );
            for d in detached {
                d.finish_unlocked_checked()
                    .expect("quarantine cleanup persists");
            }
            let saved_after = fs::read_to_string(&mem_path).expect("memory file updated");
            let parsed_after: Value = serde_json::from_str(&saved_after).unwrap();
            let full_key = format!(
                "{}|coding|sess-r29-quarantine",
                crate::agents_muse::PROVIDER_ID
            );
            assert!(
                parsed_after["sessions"]
                    .as_object()
                    .unwrap()
                    .get(&full_key)
                    .is_none(),
                "R29-P1-03: quarantined key MUST be removed from remembered sessions: {saved_after}"
            );
            assert!(
                parsed_after["quarantinedIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("ext-mutated-r29-1"))),
                "R29-P1-03: mutated external ID MUST be persisted in quarantinedIds: {saved_after}"
            );

            // Same-process next turn MUST NOT resume `ext-mutated-r29-1`:
            let _ = bridge
                .run(
                    &model("default"),
                    &coding(vec![user("initial turn"), user("follow up")]),
                    &opts,
                    &mut sink,
                )
                .expect("fresh turn after quarantine succeeds");
            assert_eq!(
                lock(&seen_resumes).last().cloned().flatten(),
                None,
                "R29-P1-03: same-process next turn MUST open fresh session (resume=None)!"
            );

            // Even if someone manually re-inserts the old external ID into `sessions` on disk
            // before restart, a freshly constructed Bridge MUST STILL refuse to resume it via
            // persisted `quarantinedIds`!
            let mut tampered = parsed_after;
            tampered["sessions"][&full_key] = json!({
                "id": "ext-mutated-r29-1",
                "users": 1,
                "digest": digest(&[Said {
                    text: "initial turn".to_owned(),
                    images: Vec::new(),
                }]),
                "at": now_millis(),
                "permissions": "ask",
            });
            fs::write(&mem_path, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();
            let bridge_restarted = Bridge::new(vec![Arc::clone(&drv) as Arc<dyn Driver>]);
            bridge_restarted.set_memory(Some(mem_path.clone()));
            let _ = bridge_restarted
                .run(
                    &model("default"),
                    &coding(vec![user("initial turn"), user("after restart")]),
                    &opts,
                    &mut sink,
                )
                .expect("restarted bridge turn succeeds");
            assert_eq!(
                lock(&seen_resumes).last().cloned().flatten(),
                None,
                "R29-P1-03: restarted Bridge MUST refuse to resume persisted quarantined external ID!"
            );
            let _ = fs::remove_dir_all(&tmp);
        }

        // =====================================================================
        // (3) R29-P0-03B + R29-P2-02: Reentrant `driver.provider()` during
        //     billing runs OUTSIDE `told_of_billing` (zero deadlock!), AND
        //     `handles_provider()` uses cached IDs without invoking `provider()`!
        // =====================================================================
        {
            struct ReentrantProviderDriver {
                armed: Arc<AtomicBool>,
                bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
                billing_reentry_ok: Arc<AtomicUsize>,
            }
            impl Driver for ReentrantProviderDriver {
                fn provider(&self) -> &'static str {
                    if self.armed.load(Ordering::Acquire)
                        && let Some(b) = lock(&self.bridge_slot).clone()
                    {
                        // R30-P2-01: Assert directly that NEITHER `told_of_billing` NOR `billing`
                        // is held across ANY `driver.provider()` invocation!
                        assert!(
                            b.told_of_billing.try_lock().is_ok(),
                            "R30-P2-01: told_of_billing MUST NOT be held while calling driver.provider()!"
                        );
                        assert!(
                            b.billing.try_lock().is_ok(),
                            "R30-P2-01: billing MUST NOT be held while calling driver.provider()!"
                        );
                        let (tx, rx) = mpsc::channel();
                        thread::spawn(move || {
                            // Re-enter BOTH `told_of_billing` AND `billing` + `live` from a worker
                            // without clobbering the installed `BillingNote` probe!
                            let _ = lock(&b.told_of_billing).len();
                            let _ = lock(&b.billing).is_some();
                            let _ = b.has_open_session_for(crate::agents_muse::PROVIDER_ID);
                            let _ = tx.send(());
                        });
                        if rx.recv_timeout(Duration::from_secs(3)).is_ok() {
                            self.billing_reentry_ok.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "Scripted"
                }
                fn prefix(&self) -> &'static str {
                    "scripted"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    struct QuickSession;
                    impl Session for QuickSession {
                        fn id(&self) -> String {
                            "quick-r29".to_owned()
                        }
                        fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                            let (tx, rx) = mpsc::channel();
                            let _ = tx.send(Event::Text("hi".to_owned()));
                            let _ = tx.send(done());
                            Ok(Running {
                                events: rx,
                                control: Arc::new(R29NoopCtrl),
                            })
                        }
                        fn close(&mut self) {}
                    }
                    Ok(Box::new(QuickSession))
                }
            }
            let armed = Arc::new(AtomicBool::new(false));
            let bridge_slot = Arc::new(Mutex::new(None));
            let billing_reentry_ok = Arc::new(AtomicUsize::new(0));
            let b_prov = Arc::new(Bridge::new(vec![Arc::new(ReentrantProviderDriver {
                armed: Arc::clone(&armed),
                bridge_slot: Arc::clone(&bridge_slot),
                billing_reentry_ok: Arc::clone(&billing_reentry_ok),
            })]));
            *lock(&bridge_slot) = Some(Arc::clone(&b_prov));
            let billing_note_reentry_ok = Arc::new(AtomicBool::new(false));
            let b_note = Arc::clone(&b_prov);
            let ok_flag = Arc::clone(&billing_note_reentry_ok);
            // Have `driver.provider()` probe `told_of_billing` + `billing` lock availability WITHOUT
            // replacing our probe `BillingNote` closure so BOTH `driver.provider()` AND `BillingNote`
            // are verified unlocked in the same `Bridge::run()`!
            b_prov.set_billing_note(Some(Arc::new(move |_| {
                assert!(
                    b_note.told_of_billing.try_lock().is_ok(),
                    "R30-P2-01: told_of_billing MUST NOT be held while invoking BillingNote callback!"
                );
                assert!(
                    b_note.billing.try_lock().is_ok(),
                    "R30-P2-01: billing MUST NOT be held while invoking BillingNote callback!"
                );
                ok_flag.store(true, Ordering::SeqCst);
                Some("api key billing".to_owned())
            })));
            armed.store(true, Ordering::Release);

            // 3a: `handles_provider()` MUST NOT invoke armed `driver.provider()`!
            assert!(b_prov.handles_provider(crate::agents_muse::PROVIDER_ID));
            assert_eq!(
                billing_reentry_ok.load(Ordering::SeqCst),
                0,
                "R29-P0-03B: handles_provider() MUST use cached provider IDs without invoking driver.provider()!"
            );

            // 3b: `Bridge::run()` invokes `tell_of_billing()` -> `driver.provider()` OUTSIDE
            // `told_of_billing` so worker `set_billing_note()` completes with ZERO deadlock!
            let (tx_run, rx_run) = mpsc::channel();
            let b_run = Arc::clone(&b_prov);
            thread::spawn(move || {
                let mut sink = R29Sink;
                let opts = options("sess-r29-billing");
                let _ = tx_run.send(b_run.run(
                    &model("default"),
                    &coding(vec![user("billing check")]),
                    &opts,
                    &mut sink,
                ));
            });
            let run_res = rx_run
                .recv_timeout(Duration::from_secs(5))
                .expect("R29-P2-02: reentrant driver.provider() in billing MUST NOT deadlock!");
            assert!(run_res.is_ok(), "billing run failed: {run_res:?}");
            assert!(
                billing_reentry_ok.load(Ordering::SeqCst) >= 1,
                "R29-P2-02: reentrant driver.provider() worker MUST have completed!"
            );
            assert!(
                billing_note_reentry_ok.load(Ordering::SeqCst),
                "R30-P2-01: BillingNote callback MUST have executed with BOTH billing and told_of_billing unlocked!"
            );
            armed.store(false, Ordering::Release);
            *lock(&bridge_slot) = None;
        }

        // =====================================================================
        // (4) R29-P2-01 + R29-P2-02: Atomic generation validation + `windows`
        //     publication in BOTH `Bridge::compact()` loop AND `Turn::apply()`!
        // =====================================================================
        {
            // 4a: Compaction loop receives stale `Event::Window` & `Event::Context` AFTER
            // `SessionContext.generation` has been bumped -> MUST NOT overwrite `self.windows`!
            struct CompactWindowSession {
                ev_tx: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
                compact_started: Arc<AtomicBool>,
            }
            impl Session for CompactWindowSession {
                fn id(&self) -> String {
                    "r29-compact-win".to_owned()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::Text("initial".to_owned()));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R29NoopCtrl),
                    })
                }
                fn compact(&mut self, _: &str) -> Result<Option<Running>, Failure> {
                    let (tx, rx) = mpsc::channel();
                    *lock(&self.ev_tx) = Some(tx);
                    self.compact_started.store(true, Ordering::Release);
                    Ok(Some(Running {
                        events: rx,
                        control: Arc::new(R29NoopCtrl),
                    }))
                }
                fn close(&mut self) {}
            }
            struct CompactWindowDriver {
                ev_tx: Arc<Mutex<Option<mpsc::Sender<Event>>>>,
                compact_started: Arc<AtomicBool>,
            }
            impl Driver for CompactWindowDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "Scripted"
                }
                fn prefix(&self) -> &'static str {
                    "scripted"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    Ok(Box::new(CompactWindowSession {
                        ev_tx: Arc::clone(&self.ev_tx),
                        compact_started: Arc::clone(&self.compact_started),
                    }))
                }
            }
            let ev_tx = Arc::new(Mutex::new(None));
            let compact_started = Arc::new(AtomicBool::new(false));
            let b_cmp = Arc::new(Bridge::new(vec![Arc::new(CompactWindowDriver {
                ev_tx: Arc::clone(&ev_tx),
                compact_started: Arc::clone(&compact_started),
            })]));
            let opts = options("sess-r29-compact-win");
            let mut sink = R29Sink;
            let _ = b_cmp
                .run(
                    &model("default"),
                    &coding(vec![user("seed")]),
                    &opts,
                    &mut sink,
                )
                .unwrap();

            let b_thr = Arc::clone(&b_cmp);
            let (cmp_tx, cmp_rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = cmp_tx.send(b_thr.compact(
                    crate::agents_muse::PROVIDER_ID,
                    "sess-r29-compact-win",
                    "",
                    &|| false,
                ));
            });
            for _ in 0..100 {
                if compact_started.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(compact_started.load(Ordering::Acquire));

            // Advance `SessionContext.generation` and publish newer window `200_000`!
            let ctx_key = format!(
                "{}|coding|sess-r29-compact-win",
                crate::agents_muse::PROVIDER_ID
            );
            let win_key = format!("{}/default", crate::agents_muse::PROVIDER_ID);
            let ctx_arc = lock(&b_cmp.contexts)
                .get(&ctx_key)
                .cloned()
                .expect("coding context registered");
            {
                let mut ctx = lock(&ctx_arc);
                ctx.generation = ctx.generation.wrapping_add(1);
                lock(&b_cmp.windows).insert(win_key.clone(), 200_000);
            }
            // Now emit stale Window(4_096) and Context(window: Some(4_096)) from compaction!
            if let Some(tx) = lock(&ev_tx).take() {
                let _ = tx.send(Event::Window(4_096));
                let _ = tx.send(Event::Context(ContextUsage {
                    occupancy: ContextOccupancy::Measured(99),
                    window: Some(4_096),
                }));
                let _ = tx.send(done());
            }
            let _ = cmp_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("compact finishes");
            assert_eq!(
                lock(&b_cmp.windows).get(&win_key).copied(),
                Some(200_000),
                "R29-P2-01: compaction loop MUST NOT overwrite windows with stale generation!"
            );

            // 4b: Mid-validation generation bump race on `Turn::apply()` — holding `ctx` lock
            // while bumping generation & publishing newer window `200_000` proves `Turn::apply`
            // validates generation + inserts `self.windows` atomically under `ctx`!
            let shared_ctx = Arc::new(Mutex::new(SessionContext {
                model: "r29-model".to_owned(),
                source: None,
                fallback: ContextUsage::default(),
                session_tokens: SessionTokens::default(),
                explicit_session_tokens: false,
                generation: 1,
            }));
            let shared_windows = Arc::new(Mutex::new(BTreeMap::new()));
            let old_turn = Arc::new(Turn {
                state: Mutex::new(TurnState::default()),
                changed: Condvar::new(),
                control: Arc::new(R29NoopCtrl),
                prefix: "scripted",
                role: Role::Coding,
                permissions: Permissions::Ask,
                agent: "Scripted",
                workspace: PathBuf::from("."),
                abandoned: AtomicBool::new(false),
                later: AtomicBool::new(false),
                model: "r29-model".to_owned(),
                windows: Arc::clone(&shared_windows),
                context: Some(Arc::clone(&shared_ctx)),
                context_generation: std::sync::atomic::AtomicU64::new(1),
                background: Book::default(),
                resumes: Mutex::new(None),
            });
            // R30-P2-01: Prove atomicity of generation check + `windows` publication with an
            // explicit barrier right between `ctx.generation == expected_ctx_gen` and
            // `windows.insert(...)`: a check-unlock-insert implementation would let the peer
            // thread acquire `shared_ctx` and bump generation before `windows.insert()`, whereas
            // the atomic `ctx -> windows` implementation MUST hold `shared_ctx` across the hook!
            let hook_entered = Arc::new(std::sync::Barrier::new(2));
            let hook_release = Arc::new(std::sync::Barrier::new(2));
            let saw_ctx_locked_in_hook = Arc::new(AtomicBool::new(false));
            {
                let shared_ctx_probe = Arc::clone(&shared_ctx);
                let entered_c = Arc::clone(&hook_entered);
                let release_c = Arc::clone(&hook_release);
                let locked_c = Arc::clone(&saw_ctx_locked_in_hook);
                let t_probe = Arc::clone(&old_turn);
                let h_probe = thread::spawn(move || {
                    TEST_BEFORE_WINDOW_PUBLISH_HOOK.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(move || {
                            entered_c.wait();
                            release_c.wait();
                        }));
                    });
                    t_probe.apply(Event::Window(8_192));
                });
                hook_entered.wait();
                // While `Turn::apply` is paused strictly AFTER generation validation and BEFORE
                // `windows.insert`, `shared_ctx` MUST still be held (try_lock fails)!
                let is_held = shared_ctx_probe.try_lock().is_err();
                locked_c.store(is_held, Ordering::SeqCst);
                hook_release.wait();
                h_probe
                    .join()
                    .expect("atomic window publish probe completes");
            }
            assert!(
                saw_ctx_locked_in_hook.load(Ordering::SeqCst),
                "R30-P2-01: Turn::apply() MUST hold SessionContext mutex continuously across generation validation and windows publication!"
            );
            assert_eq!(
                lock(&shared_windows).get("r29-model").copied(),
                Some(8_192),
                "matching-generation window publication succeeded"
            );

            // Now bump generation to 2 + publish newer 200_000 window, then verify stale turn
            // cannot overwrite `windows` for either `Event::Window` or `Event::Context`:
            {
                let mut ctx_guard = lock(&shared_ctx);
                ctx_guard.generation = 2;
                lock(&shared_windows).insert("r29-model".to_owned(), 200_000);
            }
            old_turn.apply(Event::Window(4_096));
            old_turn.apply(Event::Context(ContextUsage {
                occupancy: ContextOccupancy::Measured(50),
                window: Some(4_096),
            }));
            assert_eq!(
                lock(&shared_windows).get("r29-model").copied(),
                Some(200_000),
                "R29-P2-01: Turn::apply() MUST NOT overwrite newer window after atomic generation bump!"
            );
        }
    }

    #[test]
    fn r30_p0_02c_p1_05_external_context_drop_and_scoped_durable_quarantine() {
        use std::sync::atomic::AtomicUsize;
        struct R30NoopCtrl;
        impl Control for R30NoopCtrl {
            fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                Ok(())
            }
            fn interrupt(&self) -> Result<(), Failure> {
                Ok(())
            }
            fn steer(&self, _: &str) -> Result<(), Failure> {
                Ok(())
            }
        }
        struct R30Sink;
        impl Sink for R30Sink {
            fn text(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn thinking(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn tool(&mut self, _: &str, _: &str, _: BTreeMap<String, Value>) -> Result<(), String> {
                Ok(())
            }
            fn usage(&mut self, _: llm::Usage) {}
        }

        // =====================================================================
        // (1) R30-P0-02C: External `Arc<dyn LiveContext>` whose destructor
        //     reenters `Bridge::context_usage()` on the SAME key during BOTH
        //     `detach_for_close()` AND session replacement in `Bridge::run()`!
        // =====================================================================
        {
            struct ReentrantDropContext {
                bridge: Arc<Bridge>,
                session_id: String,
                drop_reentry_count: Arc<AtomicUsize>,
            }
            impl LiveContext for ReentrantDropContext {
                fn context(&self) -> ContextUsage {
                    ContextUsage {
                        occupancy: ContextOccupancy::Measured(42),
                        window: Some(100_000),
                    }
                }
            }
            impl Drop for ReentrantDropContext {
                fn drop(&mut self) {
                    // Reenter `Bridge::context_usage()` on the EXACT same key!
                    // If dropped while holding `live`, `ctx`, or `contexts` mutexes, this deadlocks!
                    let _ = self.bridge.context_usage(
                        crate::agents_muse::PROVIDER_ID,
                        "default",
                        &self.session_id,
                    );
                    // Also verify `live` and `contexts` locks are unlocked!
                    assert!(
                        self.bridge.live.try_lock().is_ok(),
                        "R30-P0-02C: external LiveContext destructor MUST run outside bridge.live!"
                    );
                    assert!(
                        self.bridge.contexts.try_lock().is_ok(),
                        "R30-P0-02C: external LiveContext destructor MUST run outside bridge.contexts!"
                    );
                    self.drop_reentry_count.fetch_add(1, Ordering::SeqCst);
                }
            }
            struct CtxSession {
                ext_id: String,
                ctx: Arc<dyn LiveContext>,
            }
            impl Session for CtxSession {
                fn id(&self) -> String {
                    self.ext_id.clone()
                }
                fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
                    Some(Arc::clone(&self.ctx))
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::Text("ok".to_owned()));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R30NoopCtrl),
                    })
                }
                fn close(&mut self) {}
            }
            struct CtxDriver {
                bridge_slot: Arc<Mutex<Option<Arc<Bridge>>>>,
                drop_reentry_count: Arc<AtomicUsize>,
                next_id: Arc<AtomicUsize>,
                session_id: String,
            }
            impl Driver for CtxDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "CtxDriver"
                }
                fn prefix(&self) -> &'static str {
                    "ctx"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    let b = lock(&self.bridge_slot).clone().expect("bridge wired");
                    let n = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                    let lc: Arc<dyn LiveContext> = Arc::new(ReentrantDropContext {
                        bridge: b,
                        session_id: self.session_id.clone(),
                        drop_reentry_count: Arc::clone(&self.drop_reentry_count),
                    });
                    Ok(Box::new(CtxSession {
                        ext_id: format!("ext-ctx-{n}"),
                        ctx: lc,
                    }))
                }
            }

            let bridge_slot = Arc::new(Mutex::new(None));
            let drop_reentry_count = Arc::new(AtomicUsize::new(0));
            let next_id = Arc::new(AtomicUsize::new(0));
            let bridge = Arc::new(Bridge::new(vec![Arc::new(CtxDriver {
                bridge_slot: Arc::clone(&bridge_slot),
                drop_reentry_count: Arc::clone(&drop_reentry_count),
                next_id: Arc::clone(&next_id),
                session_id: "sess-r30-drop".to_owned(),
            })]));
            *lock(&bridge_slot) = Some(Arc::clone(&bridge));

            let opts = options("sess-r30-drop");
            let mut sink = R30Sink;
            bridge
                .run(
                    &model("default"),
                    &coding(vec![user("turn 1")]),
                    &opts,
                    &mut sink,
                )
                .expect("turn 1 succeeds");
            assert_eq!(drop_reentry_count.load(Ordering::SeqCst), 0);

            // (1a) Replace live session in `Bridge::run()` (change model to force new session) ->
            // old `Arc<dyn LiveContext>` MUST drop strictly OUTSIDE `live`/`ctx`/`contexts`!
            let (tx1, rx1) = mpsc::channel();
            let b1 = Arc::clone(&bridge);
            thread::spawn(move || {
                let mut s = R30Sink;
                let o = options("sess-r30-drop");
                let _ = tx1.send(b1.run(
                    &model("other-model"),
                    &coding(vec![user("turn 2")]),
                    &o,
                    &mut s,
                ));
            });
            rx1.recv_timeout(Duration::from_secs(5))
                .expect("R30-P0-02C: session replacement in Bridge::run() MUST NOT deadlock!")
                .expect("turn 2 succeeds");
            assert!(
                drop_reentry_count.load(Ordering::SeqCst) >= 1,
                "R30-P0-02C: displaced LiveContext destructor MUST have run cleanly during replacement!"
            );

            // (1b) `detach_and_quarantine_coding_sessions()` (`Live::detach_for_close()`) ->
            // `Arc<dyn LiveContext>` MUST be carried inside `DetachedLive` and dropped strictly
            // OUTSIDE `live`/`ctx`/`contexts` in `finish_unlocked_checked()`!
            let before_detach_drops = drop_reentry_count.load(Ordering::SeqCst);
            let (tx2, rx2) = mpsc::channel();
            let b2 = Arc::clone(&bridge);
            thread::spawn(move || {
                let (detached, _qids) =
                    b2.detach_and_quarantine_coding_sessions(Some("sess-r30-drop"));
                for d in detached {
                    let _ = d.finish_unlocked_checked();
                }
                let _ = tx2.send(());
            });
            rx2.recv_timeout(Duration::from_secs(5)).expect(
                "R30-P0-02C: detach_for_close() MUST NOT deadlock when dropping LiveContext!",
            );
            assert!(
                drop_reentry_count.load(Ordering::SeqCst) > before_detach_drops,
                "R30-P0-02C: detached LiveContext destructor MUST have run cleanly outside locks!"
            );
            *lock(&bridge_slot) = None;
        }

        // =====================================================================
        // (2) R30-P1-05: Scoped quarantine preserves unrelated session B,
        //     `finish_unlocked_checked()` propagates write failures, unbounded
        //     quarantine set (>256 IDs never evicted), and `reconcile_persisted_quarantine`
        //     enforces quarantine after crash / restart!
        // =====================================================================
        {
            let tmp =
                std::env::temp_dir().join(format!("goshcoder-r30-p1-05-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&tmp).unwrap();
            let mem_path = tmp.join("agent-sessions.json");

            struct TrackSession {
                ext_id: String,
                closes: Arc<AtomicUsize>,
            }
            impl Session for TrackSession {
                fn id(&self) -> String {
                    self.ext_id.clone()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::Text("ok".to_owned()));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(R30NoopCtrl),
                    })
                }
                fn close(&mut self) {
                    self.closes.fetch_add(1, Ordering::SeqCst);
                }
            }
            struct TrackDriver {
                next_id: Arc<AtomicUsize>,
                closes_by_id: Arc<Mutex<BTreeMap<String, Arc<AtomicUsize>>>>,
                seen_resumes: Arc<Mutex<Vec<Option<String>>>>,
            }
            impl Driver for TrackDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "Track"
                }
                fn prefix(&self) -> &'static str {
                    "track"
                }
                fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
                    lock(&self.seen_resumes).push(spec.resume.clone());
                    let n = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                    let ext_id = format!("ext-r30-s-{n}");
                    let c = Arc::new(AtomicUsize::new(0));
                    lock(&self.closes_by_id).insert(ext_id.clone(), Arc::clone(&c));
                    Ok(Box::new(TrackSession { ext_id, closes: c }))
                }
            }

            let next_id = Arc::new(AtomicUsize::new(0));
            let closes_by_id = Arc::new(Mutex::new(BTreeMap::new()));
            let seen_resumes = Arc::new(Mutex::new(Vec::new()));
            let drv = Arc::new(TrackDriver {
                next_id: Arc::clone(&next_id),
                closes_by_id: Arc::clone(&closes_by_id),
                seen_resumes: Arc::clone(&seen_resumes),
            });
            let bridge = Bridge::new(vec![Arc::clone(&drv) as Arc<dyn Driver>]);
            bridge.set_memory(Some(mem_path.clone()));

            let opts_a = options("sess-r30-A");
            let opts_b = options("sess-r30-B");
            let mut sink = R30Sink;
            bridge
                .run(
                    &model("default"),
                    &coding(vec![user("A1")]),
                    &opts_a,
                    &mut sink,
                )
                .unwrap();
            bridge
                .run(
                    &model("default"),
                    &coding(vec![user("B1")]),
                    &opts_b,
                    &mut sink,
                )
                .unwrap();

            // Block `mem_path` with a directory so `finish_unlocked_checked()` fails persistence!
            let original_mem_bytes = fs::read(&mem_path).unwrap();
            fs::remove_file(&mem_path).unwrap();
            fs::create_dir_all(&mem_path).unwrap();

            // Scoped quarantine of session A ONLY:
            let (detached, q_ids) =
                bridge.detach_and_quarantine_coding_sessions(Some("sess-r30-A"));
            assert_eq!(
                q_ids,
                vec!["ext-r30-s-1".to_owned()],
                "R30-P1-05: scoped quarantine MUST extract ONLY session A's external ID!"
            );
            assert_eq!(
                detached.iter().filter(|d| d.session.is_some()).count(),
                1,
                "R30-P1-05: MUST detach ONLY session A (1 live session), leaving session B live!"
            );
            let mut saw_persist_err = false;
            for d in detached {
                if d.finish_unlocked_checked().is_err() {
                    saw_persist_err = true;
                }
            }
            assert!(
                saw_persist_err,
                "R30-P1-05: finish_unlocked_checked() MUST propagate remembered-session persistence failure!"
            );
            assert_eq!(
                lock(&closes_by_id)["ext-r30-s-2"].load(Ordering::SeqCst),
                0,
                "R30-P1-05: unrelated session B MUST remain open and untouched!"
            );
            assert_eq!(
                lock(&closes_by_id)["ext-r30-s-1"].load(Ordering::SeqCst),
                1,
                "session A closed"
            );

            // Restore pre-quarantine memory file (simulating crash / failed write before persistence!),
            // then instantiate fresh restarted Bridge and run `reconcile_persisted_quarantine` with
            // >260 quarantined IDs (proving NO 256-entry eviction cap!):
            fs::remove_dir_all(&mem_path).unwrap();
            fs::write(&mem_path, &original_mem_bytes).unwrap();
            let bridge_restarted = Bridge::new(vec![Arc::clone(&drv) as Arc<dyn Driver>]);
            bridge_restarted.set_memory(Some(mem_path.clone()));
            let mut large_q: BTreeSet<String> = (0..270).map(|i| format!("old-q-{i:03}")).collect();
            large_q.insert("ext-r30-s-1".to_owned());
            let mut pending_sids = BTreeSet::new();
            pending_sids.insert("sess-r30-A".to_owned());
            bridge_restarted
                .reconcile_persisted_quarantine(&large_q, &pending_sids)
                .expect("persisted quarantine reconciliation succeeds once disk is writable");
            let saved_json: Value =
                serde_json::from_str(&fs::read_to_string(&mem_path).unwrap()).unwrap();
            let q_arr = saved_json["quarantinedIds"].as_array().unwrap();
            assert!(
                q_arr.len() >= 271,
                "R30-P1-05: quarantine persistence MUST NOT evict entries above 256! len={}",
                q_arr.len()
            );
            // Session A MUST NOT resume `ext-r30-s-1`:
            bridge_restarted
                .run(
                    &model("default"),
                    &coding(vec![user("A1"), user("A2")]),
                    &opts_a,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(
                lock(&seen_resumes).last().cloned().flatten(),
                None,
                "R30-P1-05: restarted Bridge MUST NOT resume quarantined session A ID!"
            );
            // R31-P1-05A + R31-P2-01: Ordinary `remember_checked` persistence triggered by
            // `bridge_restarted.run()` MUST ALSO preserve all >=271 quarantined IDs on disk AND
            // across a subsequent Bridge restart (ZERO 256-entry eviction cap in `remember_checked`)!
            let saved_after_run: Value =
                serde_json::from_str(&fs::read_to_string(&mem_path).unwrap()).unwrap();
            let q_after_run = saved_after_run["quarantinedIds"].as_array().unwrap();
            assert!(
                q_after_run.len() >= 271,
                "R31-P1-05A: ordinary remember_checked persistence MUST NOT evict quarantined IDs above 256! len={}",
                q_after_run.len()
            );
            assert!(
                q_after_run.iter().any(|v| v.as_str() == Some("old-q-000"))
                    && q_after_run
                        .iter()
                        .any(|v| v.as_str() == Some("ext-r30-s-1")),
                "R31-P1-05A: oldest and newest quarantined IDs must BOTH survive ordinary remember_checked!"
            );
            let bridge_restarted_2 = Bridge::new(vec![Arc::clone(&drv) as Arc<dyn Driver>]);
            bridge_restarted_2.set_memory(Some(mem_path.clone()));
            let _ = bridge_restarted_2
                .run(
                    &model("default"),
                    &coding(vec![user("A3")]),
                    &opts_a,
                    &mut sink,
                )
                .unwrap();
            let saved_after_restart_2: Value =
                serde_json::from_str(&fs::read_to_string(&mem_path).unwrap()).unwrap();
            assert!(
                saved_after_restart_2["quarantinedIds"]
                    .as_array()
                    .unwrap()
                    .len()
                    >= 271,
                "R31-P1-05A: quarantined IDs >= 271 MUST survive restart + remember_checked!"
            );
            // Session B's remembered entry was preserved cleanly and CAN resume `ext-r30-s-2`!
            bridge_restarted
                .run(
                    &model("default"),
                    &coding(vec![user("B1"), user("B2")]),
                    &opts_b,
                    &mut sink,
                )
                .unwrap();
            assert_eq!(
                lock(&seen_resumes).last().cloned().flatten().as_deref(),
                Some("ext-r30-s-2"),
                "R30-P1-05: unrelated session B MUST retain its remembered external session!"
            );
            let _ = fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn r31_p0_02a_retained_control_dropped_strictly_outside_caller_rank3_lock() {
        // R31-P0-02A: When a failed coding turn with an unresolved/unobserved tool call sits in
        // `Bridge.retained_unobserved_turns` and owns the FINAL strong reference to an external
        // `Arc<dyn Control>` whose `Drop` acquires a caller-side lock (simulating Rank 3
        // `AutoRuntime.transition_lock` / `reload_trust`), BOTH `detach_live_coding_sessions()`
        // AND `detach_and_quarantine_coding_sessions()` MUST carry that `Arc<Turn>` out inside
        // `DetachedLive.displaced_retained_turns` WITHOUT dropping it while the caller still holds
        // its lock, and drop it strictly AFTER the caller releases its lock in
        // `DetachedLive::finish_unlocked_checked()`!
        for mode in ["detach_live", "detach_and_quarantine"] {
            use std::sync::atomic::AtomicUsize;
            struct Rank3DropControl {
                caller_rank3_lock: Arc<Mutex<()>>,
                dropped: Arc<AtomicBool>,
            }
            impl Control for Rank3DropControl {
                fn reply(&self, _: &Ask, _: &Reply) -> Result<(), Failure> {
                    Ok(())
                }
                fn interrupt(&self) -> Result<(), Failure> {
                    Ok(())
                }
                fn steer(&self, _: &str) -> Result<(), Failure> {
                    Ok(())
                }
            }
            impl Drop for Rank3DropControl {
                fn drop(&mut self) {
                    // Attempting to acquire the caller's Rank 3 lock here would IMMEDIATELY
                    // self-deadlock if `detach_*` dropped `Arc<Turn>` before returning!
                    let _guard = lock(&self.caller_rank3_lock);
                    self.dropped.store(true, Ordering::SeqCst);
                }
            }
            struct FailedToolSession {
                ext_id: String,
                caller_rank3_lock: Arc<Mutex<()>>,
                dropped: Arc<AtomicBool>,
            }
            impl Session for FailedToolSession {
                fn id(&self) -> String {
                    self.ext_id.clone()
                }
                fn send(&mut self, _: &str, _: &str) -> Result<Running, Failure> {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(Event::ToolStarted(shell("r31-tool-1", "echo hi")));
                    let _ = tx.send(Event::ToolFinished(ToolEnd {
                        id: "r31-tool-1".to_owned(),
                        output: "hi".to_owned(),
                        is_error: false,
                        background: false,
                        diff: String::new(),
                    }));
                    let _ = tx.send(done());
                    Ok(Running {
                        events: rx,
                        control: Arc::new(Rank3DropControl {
                            caller_rank3_lock: Arc::clone(&self.caller_rank3_lock),
                            dropped: Arc::clone(&self.dropped),
                        }),
                    })
                }
                fn close(&mut self) {}
            }
            struct FailedToolDriver {
                caller_rank3_lock: Arc<Mutex<()>>,
                dropped: Arc<AtomicBool>,
                seq: AtomicUsize,
            }
            impl Driver for FailedToolDriver {
                fn provider(&self) -> &'static str {
                    crate::agents_muse::PROVIDER_ID
                }
                fn name(&self) -> &'static str {
                    "FailedToolDriver"
                }
                fn prefix(&self) -> &'static str {
                    "ft"
                }
                fn open(&self, _: &Spec) -> Result<Box<dyn Session>, Failure> {
                    let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(Box::new(FailedToolSession {
                        ext_id: format!("ext-r31-ctrl-{n}"),
                        caller_rank3_lock: Arc::clone(&self.caller_rank3_lock),
                        dropped: Arc::clone(&self.dropped),
                    }))
                }
            }
            struct NoopSink;
            impl Sink for NoopSink {
                fn text(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn thinking(&mut self, _: &str) -> Result<(), String> {
                    Ok(())
                }
                fn tool(
                    &mut self,
                    _: &str,
                    _: &str,
                    _: BTreeMap<String, Value>,
                ) -> Result<(), String> {
                    Err("injected tool sink failure so turn is retained in retained_unobserved_turns".to_owned())
                }
                fn usage(&mut self, _: llm::Usage) {}
            }

            let caller_rank3_lock = Arc::new(Mutex::new(()));
            let dropped = Arc::new(AtomicBool::new(false));
            let bridge = Arc::new(Bridge::new(vec![Arc::new(FailedToolDriver {
                caller_rank3_lock: Arc::clone(&caller_rank3_lock),
                dropped: Arc::clone(&dropped),
                seq: AtomicUsize::new(0),
            })]));
            let opts = options("sess-r31-ctrl");
            let mut sink = NoopSink;
            let res = bridge.run(
                &model("default"),
                &coding(vec![user("trigger retained turn")]),
                &opts,
                &mut sink,
            );
            assert!(
                res.is_err(),
                "mode={mode}: turn must fail to populate retained_unobserved_turns"
            );
            assert!(
                !lock(&bridge.retained_unobserved_turns).is_empty(),
                "mode={mode}: precondition failed — retained_unobserved_turns must contain the failed turn!"
            );
            // Clear `live.turn` so `retained_unobserved_turns` holds the FINAL strong ref to `Turn`!
            {
                let handles: Vec<Arc<Mutex<Live>>> = lock(&bridge.live).values().cloned().collect();
                for h in handles {
                    let mut live = lock(&h);
                    live.turn = None;
                }
            }
            assert!(
                !dropped.load(Ordering::SeqCst),
                "mode={mode}: precondition failed — Control must still be alive inside retained_unobserved_turns!"
            );

            let (tx_done, rx_done) = mpsc::channel();
            let b_run = Arc::clone(&bridge);
            let lk_run = Arc::clone(&caller_rank3_lock);
            let drop_run = Arc::clone(&dropped);
            thread::spawn(move || {
                // Hold caller's Rank 3 lock across `detach_*()`!
                let rank3_guard = lock(&lk_run);
                let detached = if mode == "detach_live" {
                    b_run.detach_live_coding_sessions()
                } else {
                    b_run
                        .detach_and_quarantine_coding_sessions(Some("sess-r31-ctrl"))
                        .0
                };
                assert!(
                    !drop_run.load(Ordering::SeqCst),
                    "R31-P0-02A ({mode}): Control MUST NOT be dropped while caller holds Rank 3 lock!"
                );
                // Release caller's Rank 3 lock BEFORE running `finish_unlocked_checked()`!
                drop(rank3_guard);
                for d in detached {
                    let _ = d.finish_unlocked_checked();
                }
                let _ = tx_done.send(());
            });
            rx_done.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| {
                panic!("R31-P0-02A ({mode}): detach_* DEADLOCKED by dropping retained Control under Rank 3 lock!")
            });
            assert!(
                dropped.load(Ordering::SeqCst),
                "R31-P0-02A ({mode}): Control MUST be dropped cleanly once finish_unlocked_checked() runs!"
            );
        }
    }
}
