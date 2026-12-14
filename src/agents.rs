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
        let mut guard = lock(&self.0);
        guard.snapshot = Some(snapshot);
        guard.revision = guard.revision.wrapping_add(1);
        ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
    }

    pub fn set_if_unchanged(&self, expected_revision: u64, snapshot: AllowanceSnapshot) -> bool {
        let mut guard = lock(&self.0);
        if guard.revision != expected_revision {
            return false;
        }
        guard.snapshot = Some(snapshot);
        guard.revision = guard.revision.wrapping_add(1);
        ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
        true
    }

    pub fn update(&self, f: impl FnOnce(&mut Option<AllowanceSnapshot>)) {
        let mut guard = lock(&self.0);
        f(&mut guard.snapshot);
        guard.revision = guard.revision.wrapping_add(1);
        ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
    }

    pub fn clear(&self) {
        let mut guard = lock(&self.0);
        guard.snapshot = None;
        guard.revision = guard.revision.wrapping_add(1);
        ALLOWANCE_GLOBAL_REVISION.fetch_add(1, Ordering::Release);
    }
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
}

impl SessionContext {
    fn current(&self) -> ContextUsage {
        let Some(source) = &self.source else {
            return self.fallback;
        };
        let live = source.context();
        if live.occupancy != ContextOccupancy::Unreported {
            live
        } else {
            ContextUsage {
                occupancy: self.fallback.occupancy,
                window: live.window.or(self.fallback.window),
            }
        }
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

impl Turn {
    fn apply(&self, event: Event) {
        match event {
            Event::Window(tokens) => {
                if tokens > 0 {
                    lock(&self.windows).insert(self.model.clone(), tokens);
                    if let Some(context) = &self.context {
                        lock(context).fallback.window = Some(tokens);
                    }
                }
                return;
            }
            Event::Context(usage) => {
                if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
                    lock(&self.windows).insert(self.model.clone(), window);
                }
                if let Some(context) = &self.context {
                    lock(context).apply_event(usage);
                }
                return;
            }
            Event::SessionTokens(tokens) => {
                if let Some(context) = &self.context {
                    lock(context).record_session_tokens(tokens);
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
                    if let Some(context) = &self.context {
                        lock(context).add_turn_usage(&finish.usage);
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
    /// What the agent is told when its next turn is started for it because
    /// what it left running has ended.
    resumes_with: Option<String>,
    /// Live context usage for this session, shared with [`Bridge::contexts`]
    /// for coding sessions so reads never contend on [`Live`].
    context: Arc<Mutex<SessionContext>>,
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
            resumes_with: None,
            context: Arc::new(Mutex::new(SessionContext::default())),
        }
    }

    /// Whether the agent has a turn that is not over, or one whose outcome
    /// has not been handed on yet.
    fn busy(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| {
            let state = lock(&turn.state);
            state.finish.is_none() || !state.drained()
        })
    }

    /// Closes the agent's session and keeps what is known of it: the next
    /// message continues it. For a session nothing has used for a while.
    fn rest(&mut self) {
        self.turn = None;
        if let Some(mut session) = self.session.take() {
            let mut ctx = lock(&self.context);
            ctx.fallback = ctx.current();
            ctx.source = None;
            drop(ctx);
            session.close();
            self.rested = true;
        }
    }

    fn close(&mut self) {
        if let Some(turn) = self.turn.take() {
            turn.abandoned.store(true, Ordering::Release);
            turn.apply(Event::Finished(Finish {
                outcome: Outcome::Cancelled,
                usage: llm::Usage::default(),
            }));
        }
        if let Some(mut session) = self.session.take() {
            session.close();
        }
        *lock(&self.context) = SessionContext::default();
        self.users = 0;
        self.digest.clear();
        self.audit_read_only = false;
        self.resumed = false;
        self.rested = false;
        self.told_of_advisor = false;
        // What it left running went with it.
        lock(&self.background).clear();
        self.resumes_with = None;
    }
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
    live: Mutex<BTreeMap<String, Arc<Mutex<Live>>>>,
    /// Per-coding-session live context state, indexed by `provider|coding|session`.
    /// Separate from `live` so UI frames can read without locking a running turn.
    contexts: Mutex<BTreeMap<String, Arc<Mutex<SessionContext>>>>,
    /// Tool calls handed to the agent loop, by the id they were given.
    calls: Mutex<BTreeMap<String, Arc<Turn>>>,
    /// Active coding-agent turns (weak refs so lock ordering never nests
    /// `self.live` when checking for finished unobserved tool calls).
    coding_turns: Mutex<BTreeMap<String, std::sync::Weak<Turn>>>,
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
        Self {
            drivers,
            live: Mutex::new(BTreeMap::new()),
            contexts: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(BTreeMap::new()),
            coding_turns: Mutex::new(BTreeMap::new()),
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
        let turns: Vec<Arc<Turn>> = {
            let mut turns = lock(&self.coding_turns);
            turns.retain(|_, weak| weak.strong_count() > 0);
            turns
                .values()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        let pending: BTreeSet<String> = lock(&self.calls).keys().cloned().collect();
        turns.into_iter().any(|turn| {
            let state = lock(&turn.state);
            state.tools.iter().any(|tool| {
                if tool.end.is_none() {
                    return false;
                }
                let id = call_id(&tool.start.id);
                !tool.handed || pending.contains(&id) || in_flight.contains(&id)
            })
        })
    }

    /// How long the end of a command an agent left running is waited for
    /// before the run goes on without it ([`BACKGROUND_WAIT`]).
    pub fn set_background_wait(&self, limit: Duration) {
        *lock(&self.background_wait) = limit;
    }

    pub fn driver(&self, provider: &str) -> Option<&Arc<dyn Driver>> {
        self.drivers
            .iter()
            .find(|driver| driver.provider() == provider)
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
        *lock(&self.asker) = asker;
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
        *lock(&self.billing) = note;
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

    /// Closes all currently live coding-agent sessions (e.g. during an atomic
    /// lifecycle/profile handover so the destination phase never reuses an
    /// external agent session with stale permissions or context ownership).
    pub fn close_live_coding_sessions(&self) {
        let handles: Vec<Arc<Mutex<Live>>> = lock(&self.live)
            .iter()
            .filter(|(k, _)| k.contains("|coding|"))
            .map(|(_, v)| Arc::clone(v))
            .collect();
        for handle in handles {
            let mut live = lock(&handle);
            live.close();
            live.rested = false;
        }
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
        let Some(live) = lock(&self.live).get(&key).cloned() else {
            return;
        };
        let mut live = lock(&live);
        let Some(turn) = live.turn.take() else {
            return;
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
        lock(&self.calls).retain(|_, held| !Arc::ptr_eq(held, &turn));
        if !finished {
            turn.abandoned.store(true, Ordering::Release);
            live.close();
        }
    }

    /// Puts to rest every agent session nothing has used for `limit` and
    /// that has no turn in hand, then has each driver stop the programs no
    /// session is using. A session at rest is continued by the next message
    /// to it. Returns how many were put to rest.
    pub fn rest_idle(&self, limit: Duration) -> usize {
        let sessions = lock(&self.live).values().cloned().collect::<Vec<_>>();
        let mut rested = 0;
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
                live.rest();
                rested += 1;
            }
        }
        if rested > 0 {
            for driver in &self.drivers {
                driver.rest();
            }
            // Keep Bridge.contexts bounded across long sessions by dropping entries
            // whose Live session is no longer registered.
            let live_keys: BTreeSet<String> = lock(&self.live).keys().cloned().collect();
            let mut contexts = lock(&self.contexts);
            contexts.retain(|k, _| live_keys.contains(k));
            while contexts.len() > 128 {
                let Some(first) = contexts.keys().next().cloned() else {
                    break;
                };
                contexts.remove(&first);
            }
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
        for live in sessions.into_values() {
            lock(&live).close();
        }
        lock(&self.contexts).clear();
        lock(&self.calls).clear();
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
        let live = Arc::clone(
            lock(&self.live)
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(Live::new()))),
        );
        let mut live = lock(&live);
        live.used = Instant::now();
        // Sessions other conversations left unused are put to rest here
        // too, for a caller that has no clock of its own to do it by.
        self.rest_idle(IDLE_LIMIT);

        let users = said(context);
        // A turn left over from an earlier run. One the agent never ended
        // after being interrupted is closed with its session; one that is
        // over is dropped once the conversation has moved on or it has
        // nothing left to hand over.
        if let Some(turn) = live.turn.clone() {
            let (finished, interrupted, drained, completed) = {
                let mut state = lock(&turn.state);
                // An agent that was told to stop is given its time to end
                // the turn: one that is ending it this moment has not
                // failed to, and its session is not closed over that.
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
            // Whether this is still the conversation the turn belongs to,
            // and whether something was said since.
            let continues =
                users.len() >= live.users && digest(&users[..live.users]) == live.digest;
            let moved_on = users.len() > live.users;
            if !finished && interrupted {
                live.close();
            } else if finished && (drained || !continues || (moved_on && !completed)) {
                // What a turn that ended well still has to say is said
                // first; one that was stopped or failed is not carried into
                // the next message.
                if completed && let Some(ended) = lock(&turn.resumes).take() {
                    live.resumes_with = Some(ended);
                }
                live.turn = None;
            }
        }

        let mut turn = match live.turn.clone() {
            Some(turn) => {
                // The turn is running: anything the user added goes into it.
                if users.len() > live.users
                    && digest(&users[..live.users]) == live.digest
                    && !turn.later.load(Ordering::Acquire)
                    && lock(&turn.state).finish.is_none()
                {
                    let added = &users[live.users..];
                    // Pictures go with a message of their own: one that has
                    // some waits for the turn's end and is sent whole.
                    let steered = if added.iter().all(|said| said.images.is_empty()) {
                        turn.control.steer(&words(added))
                    } else {
                        Err(Failure::new(
                            FailureKind::Later,
                            "a message with pictures is sent when the turn is over",
                        ))
                    };
                    match steered {
                        Ok(()) => {
                            live.users = users.len();
                            live.digest = digest(&users);
                        }
                        // An agent that takes one message at a time is
                        // given it when this turn is over.
                        Err(failure) if failure.kind == FailureKind::Later => {
                            turn.later.store(true, Ordering::Release);
                        }
                        Err(failure) => {
                            turn.apply(Event::Notice(format!(
                                "{} did not take the added message: {failure}",
                                driver.name()
                            )));
                            live.users = users.len();
                            live.digest = digest(&users);
                        }
                    }
                }
                turn
            }
            None => self.start_turn(
                driver,
                &mut live,
                &key,
                (role, permissions),
                model,
                context,
                options,
                &users,
            )?,
        };
        let mut step = self.next_step(&turn, &options.cancellation, sink);
        loop {
            // The agent no longer has the session GoshCoder remembered: it
            // starts another, told the conversation so far.
            let lost_session = matches!(step, Err(Stop::Failed(_)))
                && live.resumed
                && lock(&turn.state).finish.as_ref().is_some_and(|finish| {
                    matches!(&finish.outcome, Outcome::Failed(failure)
                        if failure.kind == FailureKind::NoSession)
                });
            // What was said while the agent was busy and could not take it.
            let waiting = matches!(step, Ok(Step::Done))
                && users.len() > live.users
                && digest(&users[..live.users]) == live.digest;
            if lost_session {
                live.close();
                self.track_turn(&key, None);
                live.forgotten = true;
            } else if waiting {
                if let Some(ended) = lock(&turn.resumes).take() {
                    live.resumes_with = Some(ended);
                }
                live.turn = None;
                self.track_turn(&key, None);
                if sink.any {
                    sink.text("\n\n").map_err(Stop::Failed)?;
                }
            } else {
                break;
            }
            turn = self.start_turn(
                driver,
                &mut live,
                &key,
                (role, permissions),
                model,
                context,
                options,
                &users,
            )?;
            step = self.next_step(&turn, &options.cancellation, sink);
        }
        // What a finished turn of the work leads to, when it does not end
        // the request. Each of these begins another turn and is looked at
        // again when that one is over.
        while matches!(step, Ok(Step::Done)) && role == Role::Coding {
            // If the user queued a message while waiting on a background
            // command, stop waiting here so the agent loop delivers it at
            // once (carrying along any background summary already gathered).
            if options.has_steering.as_ref().is_some_and(|check| check()) {
                if let Some(ended) = lock(&turn.resumes).take() {
                    live.resumes_with = Some(ended);
                }
                break;
            }
            let next = if let Some(ended) = lock(&turn.resumes).take() {
                // A wait on what the agent left running is over, with
                // something to tell it: its next turn is started for it.
                // (Looked at here and not only when the next request
                // comes: the wait may end a moment after its last result
                // was handed on, inside this very request.)
                live.resumes_with = Some(ended);
                None
            } else if users.len() > live.users && digest(&users[..live.users]) == live.digest {
                // The user said something while a wait was on: it is sent.
                None
            } else if let Some(watch) = self.watch(&mut live, &turn, options.has_steering.clone()) {
                // The agent's turn is over and it left a command running
                // whose end it will report: the turn's last words are a
                // report on the way, not the end of the work. The run
                // waits for the result.
                Some(watch)
            } else {
                break;
            };
            // Set apart from what this request has already said, if it has
            // said anything.
            if sink.any {
                sink.text("\n\n").map_err(Stop::Failed)?;
            }
            turn = match next {
                Some(watch) => {
                    live.turn = Some(Arc::clone(&watch));
                    self.track_turn(&key, Some(&watch));
                    watch
                }
                None => {
                    live.turn = None;
                    self.track_turn(&key, None);
                    self.start_turn(
                        driver,
                        &mut live,
                        &key,
                        (role, permissions),
                        model,
                        context,
                        options,
                        &users,
                    )?
                }
            };
            step = self.next_step(&turn, &options.cancellation, sink);
        }
        match &step {
            Ok(Step::Done) => {
                live.turn = None;
                self.track_turn(&key, None);
            }
            Ok(Step::Tools) => {}
            Err(Stop::Cancelled) => {
                // An agent that did not stop in time is closed; the next
                // message starts it again with the conversation so far.
                let stopped = lock(&turn.state).finish.is_some();
                if stopped {
                    live.turn = None;
                } else {
                    live.close();
                }
                self.track_turn(&key, None);
            }
            Err(Stop::Failed(_)) => {
                live.turn = None;
                // A lost agent cannot be talked to again.
                if turn.abandoned.load(Ordering::Acquire) {
                    live.close();
                }
                self.track_turn(&key, None);
            }
        }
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
        let ends = live.session.as_ref()?.background()?;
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
        let ctx = lock(&entry);
        if ctx.model != model {
            return None;
        }
        let usage = ctx.current();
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
    pub fn handles_provider(&self, provider: &str) -> bool {
        self.driver(provider).is_some()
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
        let live = lock(&self.live).get(&key).cloned().ok_or_else(nothing)?;
        let mut live = lock(&live);
        if live
            .turn
            .as_ref()
            .is_some_and(|turn| lock(&turn.state).finish.is_none())
        {
            return Err(format!("Wait for {name} to finish before compacting."));
        }
        let session = live.session.as_mut().ok_or_else(nothing)?;
        let instructions = instructions.trim();
        let running = match session.compact(instructions) {
            Ok(Some(running)) => running,
            Ok(None) => {
                return Ok(format!(
                    "{name} keeps its own context and compacts it when it needs to; it cannot be asked to. Nothing was changed."
                ));
            }
            Err(failure) => return Err(failure.message),
        };
        let mut notes = Vec::new();
        let mut interrupted: Option<Instant> = None;
        loop {
            match running.events.recv_timeout(TICK) {
                Ok(Event::Notice(text)) => notes.push(text),
                Ok(Event::Window(tokens)) if tokens > 0 => {
                    lock(&self.windows).insert(format!("{provider}/{}", live.model), tokens);
                    lock(&live.context).fallback.window = Some(tokens);
                }
                Ok(Event::Context(usage)) => {
                    if let Some(window) = usage.window.filter(|&tokens| tokens > 0) {
                        lock(&self.windows).insert(format!("{provider}/{}", live.model), window);
                    }
                    lock(&live.context).apply_event(usage);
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
                    Outcome::Cancelled => return Err("compaction cancelled".to_owned()),
                    Outcome::Failed(failure) => return Err(failure.message),
                },
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if interrupted.is_none() && cancelled() {
                        interrupted = Some(Instant::now());
                        let _ = running.control.interrupt();
                    }
                    // An agent that does not stop is closed; the next
                    // message starts it again with the conversation so far.
                    if interrupted.is_some_and(|at| at.elapsed() >= self.interrupt_grace) {
                        live.close();
                        return Err("compaction cancelled".to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    live.close();
                    return Err(format!("{name} stopped answering while compacting."));
                }
            }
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

    #[allow(clippy::too_many_arguments)]
    fn start_turn(
        &self,
        driver: &Arc<dyn Driver>,
        live: &mut Live,
        key: &str,
        (role, permissions): (Role, Permissions),
        model: &llm::Model,
        context: &llm::Context,
        options: &agent::RequestOptions,
        users: &[Said<'_>],
    ) -> Result<Arc<Turn>, Stop> {
        let failed = |failure: Failure| Stop::Failed(failure.message);
        if options.cancellation.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        // The user's MCP servers go with the work itself, where it may act
        // and the agent has a documented way to be given them.
        let configured = lock(&self.mcp_servers).clone();
        let acts = role == Role::Coding && permissions != Permissions::ReadOnly;
        let mut servers = if acts && driver.takes_mcp_servers() {
            configured.clone()
        } else {
            Vec::new()
        };
        // With the advisor or Auto Mode structured audit/hardening tools on,
        // the GoshCoder MCP helper goes with coding turns (including read-only
        // audits for structured result submission and read-only advisor review,
        // never for advisor consultations and never carrying user write MCPs).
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
        // What the session may do without asking changed (the user's
        // choice, or planning began or ended), or the servers that go with
        // it did: the agent is told, or, where it cannot change a session
        // that exists, another is opened.
        let audit_ro = role == Role::Coding
            && self.audit_read_only.load(Ordering::Acquire)
            && audit_read_only_enforcement(&model.provider).uses_read_only_permission();
        let mut widened = false;
        if live.session.is_some()
            && (live.permissions != permissions
                || live.servers != servers
                || live.audit_read_only != audit_ro)
        {
            if live.audit_read_only != audit_ro {
                // Crossing the Independent Audit read-only boundary (e.g.
                // Audit <-> Hardening or Implementation) MUST NOT reuse the
                // prior external agent session in place; close cleanly so a
                // fresh session opens with the exact destination permissions
                // and MCP server set.
                live.close();
                live.rested = false;
                live.forgotten = true;
            } else {
                let allowed_more = live.permissions != permissions;
                let switched = live
                    .session
                    .as_mut()
                    .expect("checked above")
                    .set_permissions_with(permissions, &servers);
                match switched {
                    Ok(true) => {
                        live.permissions = permissions;
                        live.audit_read_only = audit_ro;
                        live.servers.clone_from(&servers);
                        widened = allowed_more && permissions == Permissions::Full;
                    }
                    Ok(false) => {
                        live.close();
                        live.forgotten = true;
                    }
                    Err(failure) => {
                        live.close();
                        return Err(failed(failure));
                    }
                }
            }
        }
        let workspace = lock(&self.workspace)
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let servers_sig = servers_digest(&servers);
        // Is this still the conversation the agent session has been in?
        let same = live.session.is_some()
            && live.model == model.id
            && live.permissions == permissions
            && live.servers == servers
            && users.len() >= live.users
            && digest(&users[..live.users]) == live.digest;
        let model_changed = live.session.is_some() && live.model != model.id;
        // A session put to rest for sitting unused is taken up where it was
        // left, when this is still the conversation it was in and it would
        // be allowed what it was (matching permissions, model, AND MCP servers).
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
        let kept_context = (live.session.is_none()
            && live.rested
            && role == Role::Coding
            && live.model == model.id)
            .then(|| lock(&live.context).current());
        if !same {
            // A change of model continues the agent's session under the new
            // one ONLY when permissions and MCP servers remained compatible;
            // a permission/server change or different conversation starts fresh.
            if model_changed
                && live.permissions == permissions
                && live.servers == servers
                && users.len() >= live.users
                && digest(&users[..live.users]) == live.digest
                && !live.agent_session.is_empty()
            {
                resume = Some((live.agent_session.clone(), live.users));
            }
            live.close();
        }
        if live.session.is_none() {
            // A GoshCoder session continued in a later run continues the
            // agent's, when the conversation still begins as it did.
            if resume.is_none() && role == Role::Coding && !live.forgotten {
                // A session is continued with what it was allowed when it
                // was left, never with more or with less, and never across
                // incompatible MCP server sets.
                resume = self.remembered(key).and_then(|memory| {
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
                resume: resume.as_ref().map(|(id, _)| id.clone()),
                instructions: match role {
                    Role::Consult => context.system_prompt.clone(),
                    Role::Coding => String::new(),
                },
                mcp_servers: servers.clone(),
            };
            let mut session = match driver.open(&spec) {
                Ok(session) => {
                    live.users = resume.as_ref().map_or(0, |(_, users)| *users);
                    live.resumed = resume.is_some();
                    live.forgotten = false;
                    session
                }
                // The remembered session is gone: start over.
                Err(_) if spec.resume.is_some() => {
                    spec.resume = None;
                    live.users = 0;
                    live.resumed = false;
                    live.forgotten = false;
                    driver.open(&spec).map_err(failed)?
                }
                Err(failure) => return Err(failed(failure)),
            };
            if role == Role::Consult
                && options.session_id.ends_with("-arbitrator")
                && !session.holds_to_reading()
            {
                session.close();
                return Err(Stop::Failed(format!(
                    "{} cannot guarantee read-only execution through its supported interface and cannot be used as an independent arbitrator.",
                    driver.name()
                )));
            }
            live.agent_session = session.id();
            let live_context = session.live_context();
            live.session = Some(session);
            live.permissions = permissions;
            live.audit_read_only = audit_ro;
            live.servers.clone_from(&servers);
            widened = permissions == Permissions::Full;
            live.model = model.id.clone();
            live.digest = digest(&users[..live.users]);
            if role == Role::Coding {
                let mut ctx = lock(&live.context);
                ctx.model = model.id.clone();
                ctx.source = live_context;
                ctx.fallback = if live.resumed {
                    kept_context.unwrap_or_default()
                } else {
                    ContextUsage::default()
                };
                drop(ctx);
                let mut contexts = lock(&self.contexts);
                contexts.insert(key.to_owned(), Arc::clone(&live.context));
                while contexts.len() > 128 {
                    let Some(first) = contexts.keys().find(|k| k.as_str() != key).cloned() else {
                        break;
                    };
                    contexts.remove(&first);
                }
            }
        }
        if role == Role::Consult
            && options.session_id.ends_with("-arbitrator")
            && live
                .session
                .as_ref()
                .is_some_and(|session| !session.holds_to_reading())
        {
            live.close();
            return Err(Stop::Failed(format!(
                "{} cannot guarantee read-only execution through its supported interface and cannot be used as an independent arbitrator.",
                driver.name()
            )));
        }

        // What is new to the agent. A session that has the conversation so
        // far gets what was said since; one that starts in the middle of it
        // gets the latest request, and the rest as background.
        let fresh = live.users == 0;
        let from = if fresh {
            users.len().saturating_sub(trailing_users(context).max(1))
        } else {
            live.users.min(users.len())
        };
        // What was said since the agent last heard, and answered by another
        // model meanwhile, is not the agent's to act on: it is told of it,
        // and acts on what is still unanswered.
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
        let mut text = match (live.resumes_with.take(), added.is_empty()) {
            // A run continued without a new message: what the agent left
            // running has ended, or the run was simply continued.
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
        // An agent that joins a conversation part-way is told what was said.
        if fresh && let Some(earlier) = earlier_conversation(context, added.len()) {
            text = format!(
                "This conversation was already under way before you joined it. What was said so far, for context only:\n\n{earlier}\n\nThe message to act on now:\n\n{text}"
            );
        }
        // An agent given the helper is told what it is for, once: a tool
        // nobody mentioned is a tool seldom used.
        if advised && !live.told_of_advisor {
            live.told_of_advisor = true;
            text = format!("{text}\n\n{ADVISOR_NOTE}");
        }
        // An agent has no plan-submission tool: it is told to answer with
        // the plan, which GoshCoder then puts up for review — ONLY when
        // Planner planning mode is actually active (never during read-only
        // Independent Audit turns, which use their own structured contract).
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
        let session = live.session.as_mut().expect("session opened above");
        // What the user should hear about their MCP servers and this
        // agent, each thing once for a session.
        if acts && !configured.is_empty() && !driver.takes_mcp_servers() {
            about_servers.push(format!(
                "{name} uses the MCP servers set up in {name} itself: the ones set up in GoshCoder are not passed to it.",
                name = driver.name()
            ));
        }
        let left_out = session.mcp_left_out();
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
        // A plan is made read-only. An agent that has no way of its own to
        // be held to that is told to change nothing, and what it asks to
        // do is refused; the user is told that this is all there is.
        let unheld = role == Role::Coding
            && permissions == Permissions::ReadOnly
            && !session.holds_to_reading()
            && !live.warned;
        // Pictures go in the form the agent's interface has for them. One
        // that has none is told there were pictures, and so is the user.
        let mut unsent = None;
        let sent = if images.is_empty() {
            session.send(&text, effort)
        } else if session.takes_images() {
            session.send_with(&text, &images, effort)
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
                if count == 1 { "a picture".to_owned() } else { pictures },
                if count == 1 { "it" } else { "them" }
            ));
            session.send(&text, effort)
        };
        let running = match sent {
            Ok(running) => running,
            Err(failure) => {
                // A session the agent turns out not to have any more is
                // started over, once, told the conversation so far.
                let lost = failure.kind == FailureKind::NoSession && live.resumed;
                live.close();
                if lost {
                    live.forgotten = true;
                    return self.start_turn(
                        driver,
                        live,
                        key,
                        (role, permissions),
                        model,
                        context,
                        options,
                        users,
                    );
                }
                return Err(failed(failure));
            }
        };
        live.users = users.len();
        live.digest = digest(users);
        if role == Role::Coding {
            let s_digest = servers_digest(&live.servers);
            self.remember(
                key,
                &live.agent_session,
                live.users,
                &live.digest,
                live.permissions,
                &s_digest,
            );
        }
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
            context: (role == Role::Coding).then(|| Arc::clone(&live.context)),
            background: Arc::clone(&live.background),
            resumes: Mutex::new(None),
        });
        // What the session left running and reported the end of while no
        // turn was open comes first in this one.
        if let Some(ends) = live
            .session
            .as_ref()
            .and_then(|session| session.background())
        {
            for end in ends.take() {
                turn.apply(Event::BackgroundFinished(end));
            }
        }
        // Work that a variable sends to a paid key instead of the agent's
        // own sign-in is said to be, before any of it is shown.
        if role == Role::Coding
            && let Some(note) = lock(&self.billing).clone()
            && !lock(&self.told_of_billing).contains(driver.provider())
            && let Some(words) = note(driver.provider())
        {
            lock(&self.told_of_billing).insert(driver.provider().to_owned());
            turn.apply(Event::Notice(words));
        }
        if unheld {
            live.warned = true;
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
        // Said each time a session starts to run without asking.
        if widened && role == Role::Coding {
            turn.apply(Event::Notice(format!(
                "{} is running with full permissions: every tool is allowed and nothing is asked first, in its own mode for that, whose safeguards are all there is. `/permissions ask` turns this off.",
                driver.name()
            )));
        }
        let pump = Arc::clone(&turn);
        let events = running.events;
        let name = driver.name();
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
                "{name} stopped answering in the middle of the turn."
            )))));
        });
        live.turn = Some(Arc::clone(&turn));
        self.track_turn(key, Some(&turn));
        Ok(turn)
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
                        while let Some(Piece::Tool(index)) = state.pieces.get(state.next) {
                            let index = *index;
                            state.tools[index].handed = true;
                            started.push(state.tools[index].start.clone());
                            state.next += 1;
                        }
                        state.written = 0;
                        drop(state);
                        let mut calls = lock(&self.calls);
                        for start in started {
                            let id = call_id(&start.id);
                            let (name, arguments) = recorded(turn.prefix, &start);
                            sink.tool(&id, &name, arguments).map_err(Stop::Failed)?;
                            calls.insert(id, Arc::clone(turn));
                        }
                        return Ok(Step::Tools);
                    }
                };
                if !delta.is_empty() {
                    state.written += delta.len();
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
                }
                // The last piece may still be growing.
                if last {
                    break;
                }
                state.next += 1;
                state.written = 0;
            }
            if let Some(finish) = state.finish.clone() {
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
        let Some(turn) = lock(&self.calls).get(id).cloned() else {
            return Err(
                "This call was made by an agent session that is no longer running.".to_owned(),
            );
        };
        let finish = |result: Result<agent::ToolResult, String>| {
            lock(&self.calls).remove(id);
            result
        };
        let mut shown = 0;
        let mut state = lock(&turn.state);
        loop {
            let Some(tool) = state
                .tools
                .iter()
                .find(|tool| call_id(&tool.start.id) == id)
            else {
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
        let path = lock(&self.memory).clone()?;
        let text = fs::read_to_string(path).ok()?;
        let entries = serde_json::from_str::<Value>(&text).ok()?;
        let entry = entries.get("sessions")?.get(key)?;
        Some(Memory {
            id: entry.get("id")?.as_str()?.to_owned(),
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

    fn remember(
        &self,
        key: &str,
        id: &str,
        users: usize,
        digest: &str,
        permissions: Permissions,
        servers_digest: &str,
    ) {
        let Some(path) = lock(&self.memory).clone() else {
            return;
        };
        if id.is_empty() || key.ends_with("|unsaved") {
            return;
        }
        let mut sessions = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("sessions").and_then(Value::as_object).cloned())
            .unwrap_or_default();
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
        let document = json!({"version": 1, "sessions": sessions});
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&document) {
            let _ = write_private(&path, &text);
        }
    }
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

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temporary, path)
}

// ---------------------------------------------------------------------------
// The process-wide bridge

static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();

/// Installs the bridge the provider layer and the interface use. The first
/// call wins; later ones return what is installed.
pub fn install(bridge: Bridge) -> Arc<Bridge> {
    Arc::clone(BRIDGE.get_or_init(|| Arc::new(bridge)))
}

/// The installed bridge.
pub fn bridge() -> Option<Arc<Bridge>> {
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
fn override_variable(provider: &str) -> &'static str {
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
}
