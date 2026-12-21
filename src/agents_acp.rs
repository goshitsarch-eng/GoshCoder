//! Coding agents that speak the Agent Client Protocol, as driven agents
//! ([`crate::agents`]): Antigravity, GitHub Copilot CLI and Kiro.
//!
//! Each serves the protocol, version 1, on its standard streams, which is
//! the interface its vendor documents for running the agent inside another
//! program's interface (the protocol itself: <https://agentclientprotocol.com>):
//!
//! - `agy acp` (<https://antigravity.google/docs/ide/extensions/acp>), whose
//!   terms name the use: "wrapping it with a third-party user interface
//!   (e.g., via agent client protocol)";
//! - `copilot --acp`
//!   (<https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server>):
//!   "It allows you to use Copilot CLI as an agent in any third-party tools,
//!   IDEs, or automation systems that support this protocol";
//! - `kiro-cli acp` (<https://kiro.dev/docs/cli/acp>): "Any editor
//!   supporting ACP can integrate Kiro by spawning `kiro-cli acp` and
//!   communicating via JSON-RPC over stdio".
//!
//! The agent, its tools, its permission rules and its sign-in stay the
//! vendor's: GoshCoder sends prompts, shows what comes back, and answers
//! what is asked. It never calls the protocol's `authenticate`, never
//! answers a request for a token, and never asks an agent to let the
//! client supply credentials, so nothing here can move a session from the
//! user's plan to anything else.
//!
//! What this client relies on:
//!
//! - `initialize` with protocol version 1, identifying itself as `goshcoder`
//!   and offering none of the optional client services (no file system, no
//!   terminal), so the agent uses its own;
//! - `session/new`, `session/resume` (or `session/load`), `session/close`,
//!   each of the first three with the user's own MCP servers for work that
//!   may act, in the protocol's shape: a server that is a program always,
//!   one reached over HTTP or SSE only when the agent says it takes those
//!   (`agentCapabilities.mcpCapabilities`);
//! - `session/prompt`, whose answer ends the turn, and the `session/update`
//!   notifications `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
//!   `tool_call_update`, `usage_update` and `notice`;
//! - `session/request_permission`, answered with the option the user chose,
//!   or `cancelled` when the turn is stopped;
//! - `session/cancel`;
//! - `session/set_config_option` (and the older `session/set_mode`) for the
//!   model, the thinking level and the planning mode, each chosen from what
//!   the agent itself lists;
//! - for work the user chose to run with full permissions, the agent's own
//!   switch for that where it has one ([`Full`]). Antigravity's is a flag of
//!   `agy acp`, `--dangerously-skip-permissions` ("Auto-approve all tool
//!   permission requests"), and Copilot CLI's is `--allow-all` ("Enable all
//!   permissions"). A flag holds for every session of one run of the agent,
//!   so that work gets a run of its own, and a session that is to ask, or
//!   only to read, is never served by it. Kiro's is a policy preset asked
//!   for with the session (`_meta.kiro.policyPreset: ["allow-all"]`).
//!
//! The driver is written against the protocol, not against Antigravity:
//! what is specific to it is one [`Profile`].

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    agents::{
        self, Activity, AllowanceKind, AllowanceSlot, AllowanceSnapshot, AllowanceWindow, Ask,
        AskKind, Choice, ContextOccupancy, ContextUsage, Control, DEFAULT_ALLOWANCE_STALE_MS,
        Driver, Event, Failure, FailureKind, Finish, LiveContext, ModelIdentitySource, Outcome,
        Permissions, Reply, ResolvedAgentIdentity, Role, Running, Session, SessionTokens, Spec,
        ToolEnd, ToolStart, bump_model_identity_revision, normalize_requested_model_key,
        now_epoch_ms, resolve_agent_model_identity,
    },
    agents_rpc::{self, Connection, Handler, Incoming, Launcher, Lost, RpcError, lock, text},
    llm,
};

pub const PROVIDER_ID: &str = "antigravity";
/// The prefix Antigravity's tool calls are recorded under.
pub const PREFIX: &str = "agy_";
/// Overrides where the `agy` program is looked for.
pub const BINARY_ENVIRONMENT: &str = "GOSHCODER_AGY_BIN";

/// The provider GitHub Copilot CLI's models belong to.
pub const COPILOT_PROVIDER_ID: &str = "copilot-cli";
pub const COPILOT_PREFIX: &str = "copilot_";
pub const COPILOT_BINARY_ENVIRONMENT: &str = "GOSHCODER_COPILOT_BIN";
/// The variables that make Copilot CLI use something other than the
/// account it is signed in to: another GitHub token, or a model provider of
/// the user's own.
pub const COPILOT_BILLING_ENVIRONMENT: [&str; 7] = [
    "COPILOT_GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "COPILOT_PROVIDER_BASE_URL",
    "COPILOT_PROVIDER_API_KEY",
    "COPILOT_PROVIDERS_CONFIG",
    "COPILOT_OFFLINE",
];

/// The provider Kiro's models belong to.
pub const KIRO_PROVIDER_ID: &str = "kiro-cli";
pub const KIRO_PREFIX: &str = "kiro_";
pub const KIRO_BINARY_ENVIRONMENT: &str = "GOSHCODER_KIRO_BIN";

/// The provider Kimi Code CLI's models belong to. (`kimi-coding` is the
/// Kimi Code API; this is the program.)
pub const KIMI_PROVIDER_ID: &str = "kimi-cli";
pub const KIMI_PREFIX: &str = "kimi_";
pub const KIMI_BINARY_ENVIRONMENT: &str = "GOSHCODER_KIMI_BIN";
/// The variables that make Kimi Code CLI use a model of the user's own
/// naming, with its key, instead of the account it is signed in to.
pub const KIMI_BILLING_ENVIRONMENT: [&str; 2] = ["KIMI_MODEL_API_KEY", "KIMI_CODE_BASE_URL"];

/// The provider Mistral Vibe's models belong to. (`mistral` is the Mistral
/// API.)
pub const VIBE_PROVIDER_ID: &str = "mistral-vibe";
pub const VIBE_PREFIX: &str = "vibe_";
pub const VIBE_BINARY_ENVIRONMENT: &str = "GOSHCODER_VIBE_BIN";
/// A key in the environment is used before the one Vibe was set up with.
pub const VIBE_BILLING_ENVIRONMENT: [&str; 1] = ["MISTRAL_API_KEY"];

/// The provider OpenCode's models belong to. (`opencode` and `opencode-go`
/// are OpenCode's own model services.)
pub const OPENCODE_PROVIDER_ID: &str = "opencode-cli";
pub const OPENCODE_PREFIX: &str = "opencode_";
pub const OPENCODE_BINARY_ENVIRONMENT: &str = "GOSHCODER_OPENCODE_BIN";

/// The provider Grok Build's models belong to. (`xai` is the xAI API.)
pub const GROK_PROVIDER_ID: &str = "grok-build";
pub const GROK_PREFIX: &str = "grok_";
pub const GROK_BINARY_ENVIRONMENT: &str = "GOSHCODER_GROK_BIN";

/// The provider Devin's models belong to.
pub const DEVIN_PROVIDER_ID: &str = "devin-cli";
pub const DEVIN_PREFIX: &str = "devin_";
pub const DEVIN_BINARY_ENVIRONMENT: &str = "GOSHCODER_DEVIN_BIN";
/// Devin's protocol server uses this key's account before the one signed
/// in to with `devin auth login`.
pub const DEVIN_BILLING_ENVIRONMENT: [&str; 1] = ["WINDSURF_API_KEY"];

/// How long a request that is only an acknowledgement may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Starting the agent, and opening a session (which connects its MCP
/// servers, and for `session/load` replays the conversation).
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// The protocol version this client speaks.
const PROTOCOL_VERSION: u64 = 1;
/// The protocol's "authentication required".
const AUTH_REQUIRED: i64 = -32000;
/// Lines of a proposed change shown with the request to allow it.
const PREVIEW_LINES: usize = 40;

/// How an agent is given full permissions, when the user chose them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Full {
    /// It has no switch of its own: each request for permission it makes is
    /// answered yes here.
    Answered,
    /// The arguments it is started with instead of the ordinary ones. They
    /// hold for every session of that run, so the run serves that work and
    /// nothing else.
    Launch(&'static [&'static str]),
    /// A mode of the session, by any of these ids or names, in which the
    /// agent allows everything itself. A session that does not offer one is
    /// not given the work: nothing lesser is put in its place.
    Mode(&'static [&'static str]),
    /// A member of `_meta` on `session/new` and `session/load`:
    /// `_meta.<vendor>.<key>: [<value>]`. Asked for only of an agent that
    /// names the vendor in what it says it can do; one that does not is
    /// [`Full::Answered`].
    Preset {
        vendor: &'static str,
        key: &'static str,
        value: &'static str,
    },
}

/// What differs between one agent that speaks the protocol and another.
#[derive(Clone, Copy)]
pub struct Profile {
    pub provider: &'static str,
    pub prefix: &'static str,
    pub name: &'static str,
    /// The program, the variable that says where it is, and the arguments
    /// that start it serving the protocol.
    pub program: &'static str,
    pub binary_environment: &'static str,
    pub arguments: &'static [&'static str],
    pub signed_out: &'static str,
    pub not_installed: &'static str,
    /// Whether a prompt sent while a turn runs joins that turn. The protocol
    /// does not say; Antigravity documents that it does.
    pub steers: bool,
    pub full: Full,
    /// The arguments that start the agent unable to change anything, where
    /// it documents some: a run of its own for consultations and for
    /// planning. Without any, a session is held to reading by one of
    /// `reading_modes`, where the agent lists one.
    pub reading: &'static [&'static str],
    /// The modes of a session, by id or name and in order of preference,
    /// that are for looking without touching.
    pub reading_modes: &'static [&'static str],
    /// Whether the mode chosen from `reading_modes` is one in which the
    /// agent asks before every tool, rather than one in which it has none
    /// that change anything. Such a session reads because the requests to
    /// read and to search are allowed here and every other is declined.
    pub reads_by_asking: bool,
    /// Whether a mode from `reading_modes` keeps the agent from changing
    /// anything. OpenCode's stops its edits and leaves its shell to
    /// permissions that allow everything unless the user changed them, so
    /// it is a planning mode and no more.
    pub reading_holds: bool,
    /// Whether the agent, left as it starts, asks before it writes a file
    /// or runs a command that changes something. One that does is held to
    /// reading by having every request declined, whatever mode it is in.
    pub asks_before_changing: bool,
    /// The command that compacts its context when sent as a message, for an
    /// agent that takes its commands that way and lists this one.
    pub compact: Option<&'static str>,
}

/// Antigravity, as `agy acp`.
pub const ANTIGRAVITY: Profile = Profile {
    provider: PROVIDER_ID,
    prefix: PREFIX,
    name: "Antigravity",
    program: "agy",
    binary_environment: BINARY_ENVIRONMENT,
    arguments: &["acp"],
    signed_out: "Antigravity is not signed in. Run `agy` in a terminal and sign in there, then send the message again.",
    not_installed: "Antigravity's command-line agent is not installed, or `agy` is not on PATH. Install it from https://antigravity.google/docs/install, run `agy` once and sign in, then try again.",
    steers: true,
    full: Full::Launch(&["acp", "--dangerously-skip-permissions"]),
    reading: &[],
    reading_modes: &PLANNING_MODES,
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: false,
    compact: None,
};

/// GitHub Copilot CLI, as `copilot --acp`. A second prompt during a turn is
/// not documented to join it, so a message waits for the turn's end.
pub const COPILOT: Profile = Profile {
    provider: COPILOT_PROVIDER_ID,
    prefix: COPILOT_PREFIX,
    name: "GitHub Copilot CLI",
    program: "copilot",
    binary_environment: COPILOT_BINARY_ENVIRONMENT,
    arguments: &["--acp"],
    signed_out: "GitHub Copilot CLI is not signed in. Run `copilot login` in a terminal, then send the message again.",
    not_installed: "GitHub Copilot CLI is not installed, or `copilot` is not on PATH. Install it (https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli), run `copilot login`, then try again.",
    steers: false,
    full: Full::Launch(&["--acp", "--allow-all"]),
    // "Deny rules always take precedence over allow rules": no shell, and
    // nothing written, whatever else is set.
    reading: &["--acp", "--deny-tool=shell", "--deny-tool=write"],
    reading_modes: &PLANNING_MODES,
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: false,
    compact: Some("/compact"),
};

/// Kiro, as `kiro-cli acp`. Its current server takes full permissions as a
/// policy preset with the session; its launch flag for them belongs to the
/// older server, and passing it would keep a current install on that one.
pub const KIRO: Profile = Profile {
    provider: KIRO_PROVIDER_ID,
    prefix: KIRO_PREFIX,
    name: "Kiro",
    program: "kiro-cli",
    binary_environment: KIRO_BINARY_ENVIRONMENT,
    arguments: &["acp"],
    signed_out: "Kiro is not signed in. Run `kiro-cli login` in a terminal, then send the message again.",
    not_installed: "Kiro's command-line agent is not installed, or `kiro-cli` is not on PATH. Install it from https://kiro.dev/docs/cli, run `kiro-cli login`, then try again.",
    steers: false,
    full: Full::Preset {
        vendor: "kiro",
        key: "policyPreset",
        value: "allow-all",
    },
    reading: &[],
    reading_modes: &PLANNING_MODES,
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: false,
    compact: None,
};

/// Kimi Code CLI, as `kimi acp`. Its `auto` mode is the one in which
/// "everything runs and is decided automatically"; `yolo`, for all its
/// name, still asks about what it finds risky. A second prompt during a
/// turn is refused as busy.
pub const KIMI: Profile = Profile {
    provider: KIMI_PROVIDER_ID,
    prefix: KIMI_PREFIX,
    name: "Kimi Code CLI",
    program: "kimi",
    binary_environment: KIMI_BINARY_ENVIRONMENT,
    arguments: &["acp"],
    signed_out: "Kimi Code CLI is not signed in. Run `kimi login` in a terminal, then send the message again.",
    not_installed: "Kimi Code CLI is not installed, or `kimi` is not on PATH. Install it (https://moonshotai.github.io/kimi-code/en/), run `kimi login`, then try again.",
    steers: false,
    full: Full::Mode(&["auto"]),
    reading: &[],
    reading_modes: &["plan"],
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: true,
    compact: Some("/compact"),
};

/// Mistral Vibe, as `vibe-acp`. Its modes are its approval policies; it has
/// no planning mode, and as it starts it writes files without asking. Its
/// `ask` policy asks before every tool, which is how it is held to reading.
pub const VIBE: Profile = Profile {
    provider: VIBE_PROVIDER_ID,
    prefix: VIBE_PREFIX,
    name: "Mistral Vibe",
    program: "vibe-acp",
    binary_environment: VIBE_BINARY_ENVIRONMENT,
    arguments: &[],
    signed_out: "Mistral Vibe is not signed in. Run `vibe --setup` in a terminal (`vibe-acp` uses what it stores), then send the message again.",
    not_installed: "Mistral Vibe is not installed, or `vibe-acp` is not on PATH. Install it (https://docs.mistral.ai/vibe/code/cli), run `vibe --setup`, then try again.",
    steers: false,
    full: Full::Mode(&["auto-approve"]),
    reading: &[],
    reading_modes: &["ask"],
    reads_by_asking: true,
    reading_holds: true,
    asks_before_changing: false,
    compact: Some("/compact"),
};

/// OpenCode, as `opencode acp`. Unless the user's own OpenCode permissions
/// say otherwise it allows everything already, so there is nothing to
/// switch for full permissions and nothing here that makes it ask. Its
/// `plan` mode keeps it from editing and leaves the shell to those
/// permissions.
pub const OPENCODE: Profile = Profile {
    provider: OPENCODE_PROVIDER_ID,
    prefix: OPENCODE_PREFIX,
    name: "OpenCode",
    program: "opencode",
    binary_environment: OPENCODE_BINARY_ENVIRONMENT,
    arguments: &["acp"],
    signed_out: "OpenCode is not signed in to a provider. Run `opencode auth login` in a terminal, then send the message again.",
    not_installed: "OpenCode is not installed, or `opencode` is not on PATH. Install it (https://opencode.ai/docs/), run `opencode auth login`, then try again.",
    steers: false,
    full: Full::Answered,
    reading: &[],
    reading_modes: &["plan"],
    reads_by_asking: false,
    reading_holds: false,
    asks_before_changing: false,
    compact: Some("/compact"),
};

/// Grok Build, as `grok agent stdio`. Started with `--always-approve` it
/// runs "without interactive tool-permission prompts". As it starts
/// otherwise, only what reads runs unasked.
pub const GROK: Profile = Profile {
    provider: GROK_PROVIDER_ID,
    prefix: GROK_PREFIX,
    name: "Grok Build",
    program: "grok",
    binary_environment: GROK_BINARY_ENVIRONMENT,
    arguments: &["agent", "stdio"],
    signed_out: "Grok Build is not signed in. Run `grok login` in a terminal, then send the message again.",
    not_installed: "Grok Build is not installed, or `grok` is not on PATH. Install it (https://docs.grok.com/build/overview), run `grok login`, then try again.",
    steers: false,
    full: Full::Launch(&["agent", "--always-approve", "stdio"]),
    reading: &[],
    // Its ask mode refuses edits and commands; its plan mode gates edits
    // and not the shell.
    reading_modes: &["ask", "plan"],
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: true,
    compact: Some("/compact"),
};

/// Devin, as `devin acp`. Its mode for allowing everything is the one its
/// own clients list as Bypass Permissions.
pub const DEVIN: Profile = Profile {
    provider: DEVIN_PROVIDER_ID,
    prefix: DEVIN_PREFIX,
    name: "Devin",
    program: "devin",
    binary_environment: DEVIN_BINARY_ENVIRONMENT,
    arguments: &["acp"],
    signed_out: "Devin is not signed in. Run `devin auth login` in a terminal, then send the message again.",
    not_installed: "Devin's command-line agent is not installed, or `devin` is not on PATH. Install it (https://docs.devin.ai/cli), run `devin auth login`, then try again.",
    steers: false,
    full: Full::Mode(&["bypass permissions", "bypass", "dangerous"]),
    reading: &[],
    reading_modes: &["plan"],
    reads_by_asking: false,
    reading_holds: true,
    asks_before_changing: true,
    compact: Some("/compact"),
};

/// Every agent this driver knows.
pub const PROFILES: [Profile; 8] = [
    ANTIGRAVITY,
    COPILOT,
    KIRO,
    KIMI,
    VIBE,
    OPENCODE,
    GROK,
    DEVIN,
];

impl Profile {
    /// Where the program is: the override, else the first on `PATH`, else
    /// where its installer puts it.
    pub fn find(&self, lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
        let named = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let program = self.program;
        let mut usual = Vec::new();
        if let Some(home) = named("HOME").or_else(|| named("USERPROFILE")) {
            usual.push(PathBuf::from(home).join(".local").join("bin").join(program));
        }
        match self.provider {
            PROVIDER_ID => {
                if let Some(local) = named("LOCALAPPDATA") {
                    usual.push(PathBuf::from(local).join("agy").join("bin").join("agy.exe"));
                }
            }
            KIRO_PROVIDER_ID => {
                if let Some(programs) = named("ProgramFiles") {
                    usual.push(
                        PathBuf::from(programs)
                            .join("Kiro-Cli")
                            .join("kiro-cli.exe"),
                    );
                }
            }
            // "installs OpenCode to `$HOME/.opencode/bin`".
            OPENCODE_PROVIDER_ID => {
                if let Some(home) = named("HOME").or_else(|| named("USERPROFILE")) {
                    let bin = PathBuf::from(home).join(".opencode").join("bin");
                    usual.push(bin.join("opencode"));
                    usual.push(bin.join("opencode.exe"));
                }
            }
            // On Windows its installer adds `%USERPROFILE%\.grok\bin`.
            GROK_PROVIDER_ID => {
                if let Some(home) = named("USERPROFILE").or_else(|| named("HOME")) {
                    let bin = PathBuf::from(home).join(".grok").join("bin");
                    usual.push(bin.join("grok"));
                    usual.push(bin.join("grok.exe"));
                }
            }
            _ => {}
        }
        agents::find_program(program, self.binary_environment, &usual, &lookup)
    }
}

/// Where the `agy` program is.
pub fn find_binary(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    ANTIGRAVITY.find(lookup)
}

// ---------------------------------------------------------------------------
// What the agent lets a client choose

/// One of the agent's pickers.
#[derive(Clone, Debug, Default)]
struct Select {
    id: String,
    category: String,
    current: String,
    /// `(value, name)`.
    values: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
struct Options {
    selects: Vec<Select>,
    /// `(id, name)` of the session modes, where the agent lists them the
    /// older way.
    modes: Vec<(String, String)>,
}

/// Letters and digits, lowercased: `Extra High`, `extra-high` and
/// `extraHigh` are one name.
fn plain(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

impl Options {
    fn read(answer: &Value) -> Self {
        let mut selects = Vec::new();
        for option in answer
            .get("configOptions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = text(Some(option), "type");
            if !kind.is_empty() && kind != "select" {
                continue;
            }
            let mut values = Vec::new();
            for entry in option
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                // A group holds the entries one level down.
                match entry.get("options").and_then(Value::as_array) {
                    Some(grouped) => values.extend(
                        grouped
                            .iter()
                            .map(|entry| (text(Some(entry), "value"), text(Some(entry), "name"))),
                    ),
                    None => values.push((text(Some(entry), "value"), text(Some(entry), "name"))),
                }
            }
            values.retain(|(value, _)| !value.is_empty());
            selects.push(Select {
                id: text(Some(option), "id"),
                category: text(Some(option), "category"),
                current: text(Some(option), "currentValue"),
                values,
            });
        }
        let modes = answer
            .get("modes")
            .and_then(|modes| modes.get("availableModes"))
            .and_then(Value::as_array)
            .map(|modes| {
                modes
                    .iter()
                    .map(|mode| (text(Some(mode), "id"), text(Some(mode), "name")))
                    .filter(|(id, _)| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self { selects, modes }
    }

    /// The picker of a category; an agent that names none is read by the
    /// picker's id.
    fn select(&self, category: &str) -> Option<&Select> {
        self.selects
            .iter()
            .find(|select| select.category == category)
            .or_else(|| self.selects.iter().find(|select| select.id == category))
    }

    /// The models the agent offers: `(value, name)`.
    fn models(&self) -> Vec<(String, String)> {
        self.select("model")
            .map(|select| select.values.clone())
            .unwrap_or_default()
    }

    /// The agent's value for `wanted`, which may be its value or its name.
    fn value_of(select: &Select, wanted: &[&str]) -> Option<String> {
        wanted.iter().find_map(|wanted| {
            let exact = select.values.iter().find(|(value, _)| value == wanted);
            let loose = || {
                let wanted = plain(wanted);
                select
                    .values
                    .iter()
                    .find(|(value, name)| plain(value) == wanted || plain(name) == wanted)
            };
            exact.or_else(loose).map(|(value, _)| value.clone())
        })
    }
}

/// What agents call the mode in which they look and do not touch.
const PLANNING_MODES: [&str; 4] = ["plan", "planner", "planning", "kiro_planner"];

/// The names an agent may give GoshCoder's reasoning levels.
fn effort_names(effort: &str) -> &'static [&'static str] {
    match effort {
        "off" => &["off", "none"],
        "minimal" => &["minimal", "low"],
        "low" => &["low"],
        "medium" => &["medium"],
        "high" => &["high"],
        "xhigh" => &["xhigh", "extra", "extra high"],
        "max" => &["max", "maximum"],
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// One session's view of the event stream

#[derive(Default)]
struct ToolState {
    announced: bool,
    finished: bool,
    title: String,
    name: String,
    kind: String,
    input: Value,
    output: Value,
    locations: Vec<String>,
    content: Vec<Value>,
    /// The text of `content` already passed on.
    shown: String,
}

impl ToolState {
    fn merge(&mut self, update: &Value) {
        for (field, slot) in [
            ("title", &mut self.title),
            ("name", &mut self.name),
            ("kind", &mut self.kind),
        ] {
            if let Some(value) = update.get(field).and_then(Value::as_str) {
                value.clone_into(slot);
            }
        }
        if let Some(input) = update.get("rawInput").filter(|input| !input.is_null()) {
            self.input = input.clone();
        }
        if let Some(output) = update.get("rawOutput").filter(|output| !output.is_null()) {
            self.output = output.clone();
        }
        if let Some(locations) = update.get("locations").and_then(Value::as_array) {
            self.locations = locations
                .iter()
                .map(|location| text(Some(location), "path"))
                .filter(|path| !path.is_empty())
                .collect();
        }
        // The content of an update replaces what was there.
        if let Some(content) = update.get("content").and_then(Value::as_array) {
            self.content.clone_from(content);
        }
    }

    fn arguments(&self) -> BTreeMap<String, Value> {
        let mut arguments = BTreeMap::new();
        match &self.input {
            Value::Object(object) => arguments.extend(object.clone()),
            Value::Null => {}
            other => {
                arguments.insert("input".to_owned(), other.clone());
            }
        }
        arguments
    }

    fn argument(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|name| match self.input.get(*name) {
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            Some(Value::Array(parts)) if !parts.is_empty() => Some(
                parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
    }

    /// The file the call is about: where the agent says it is working, else
    /// what its arguments or its proposed change name.
    fn path(&self) -> Option<String> {
        self.locations
            .first()
            .cloned()
            .or_else(|| {
                self.argument(&[
                    "path",
                    "file_path",
                    "filePath",
                    "absolute_path",
                    "file",
                    "filename",
                ])
            })
            .or_else(|| {
                self.content
                    .iter()
                    .find(|item| text(Some(item), "type") == "diff")
                    .map(|item| text(Some(item), "path"))
                    .filter(|path| !path.is_empty())
            })
    }

    fn command(&self) -> String {
        self.argument(&["command", "cmd", "script"])
            .unwrap_or_else(|| self.title.clone())
    }

    /// The protocol gives every call a kind; the kind, not the tool's name,
    /// says what the call does.
    fn activity(&self) -> Activity {
        let path = self.path();
        match self.kind.as_str() {
            "execute" => {
                let command = self.command();
                if command.is_empty() {
                    Activity::Other
                } else {
                    Activity::Shell { command }
                }
            }
            // Deleting and moving change files as an edit does.
            "edit" | "delete" | "move" => {
                path.map_or(Activity::Other, |path| Activity::Edit { path })
            }
            "read" => path.map_or(Activity::Other, |path| Activity::Read { path }),
            "search" => {
                let pattern = self
                    .argument(&["pattern", "query", "regex", "glob"])
                    .unwrap_or_else(|| self.title.clone());
                if pattern.is_empty() {
                    Activity::Other
                } else {
                    Activity::Search { pattern }
                }
            }
            _ => agents::classify(&self.tool_name(), &self.arguments()),
        }
    }

    fn tool_name(&self) -> String {
        [&self.name, &self.kind]
            .into_iter()
            .find(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| "tool".to_owned())
    }

    fn start(&self, id: &str) -> ToolStart {
        ToolStart {
            id: id.to_owned(),
            name: self.tool_name(),
            arguments: self.arguments(),
            activity: self.activity(),
            label: self.title.clone(),
        }
    }

    /// What the call wrote out, as text.
    fn words(&self) -> String {
        self.content
            .iter()
            .filter(|item| text(Some(item), "type") == "content")
            .map(|item| text(item.get("content"), "text"))
            .filter(|words| !words.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The changes the call proposes or made, as a diff.
    fn diff(&self) -> String {
        self.content
            .iter()
            .filter(|item| text(Some(item), "type") == "diff")
            .map(|item| {
                agents::line_diff(&text(Some(item), "oldText"), &text(Some(item), "newText"))
            })
            .filter(|diff| !diff.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn end(&self, id: &str, failed: bool, cwd: &Path) -> ToolEnd {
        let mut output = self.words();
        if output.is_empty() {
            output = match &self.output {
                Value::Null => String::new(),
                Value::String(words) => words.clone(),
                other => other.to_string(),
            };
        }
        let diff = self.diff();
        if output.is_empty()
            && !diff.is_empty()
            && let Some(path) = self.path()
        {
            output = format!("Changed {}.", agents::workspace_path(&path, cwd));
        }
        ToolEnd {
            id: id.to_owned(),
            output,
            is_error: failed,
            background: false,
            diff,
        }
    }
}

#[derive(Default)]
struct Fold {
    events: Option<Sender<Event>>,
    /// Prompts sent and not yet answered: the turn ends with the last.
    open: usize,
    interrupted: bool,
    outcome: Option<Outcome>,
    tools: BTreeMap<String, ToolState>,
    /// Whether text was passed on, the message it belonged to, and whether
    /// something else happened since.
    spoke: bool,
    message: String,
    broke: bool,
    thought: String,
    /// Requests for permission not yet answered: the ask's id, and the id
    /// of the agent's request.
    pending: BTreeMap<String, Value>,
}

/// Verified runtime model and reasoning effort reported by an ACP agent's
/// `configOptions` (`category == "model"` and `"thought_level"` / `"reasoning_effort"`).
#[derive(Default)]
struct AcpRuntimeIdentity {
    /// Requested model key -> `(verified_model_id, official_display_name, effective_effort)`.
    by_requested: BTreeMap<String, (String, Option<String>, Option<String>)>,
}

impl AcpRuntimeIdentity {
    fn record_options(&mut self, requested_key: &str, options: &Options) -> bool {
        let Some(model_sel) = options.select("model") else {
            return false;
        };
        let cur = model_sel.current.trim();
        if cur.is_empty() || agents::is_generic_default_id(cur) {
            return false;
        }
        let display = model_sel
            .values
            .iter()
            .find(|(v, _)| v == cur)
            .map(|(_, name)| name.trim().to_owned())
            .filter(|n| !n.is_empty());
        let effort = options
            .select("thought_level")
            .or_else(|| options.select("reasoning_effort"))
            .map(|s| s.current.trim().to_owned())
            .filter(|s| !s.is_empty());
        let next = (cur.to_owned(), display, effort);
        if self.by_requested.get(requested_key) == Some(&next) {
            return false;
        }
        self.by_requested.insert(requested_key.to_owned(), next);
        true
    }
}

struct Shared {
    session: String,
    requested_key: String,
    cwd: PathBuf,
    profile: Profile,
    fold: Mutex<Fold>,
    /// Tokens in the agent's context, as it last reported them.
    used: AtomicU64,
    /// Live context occupancy and effective window reported via `usage_update`.
    context: Mutex<ContextUsage>,
    /// Cumulative session tokens reported via `PromptResponse.usage`, kept
    /// strictly separate from active context occupancy (`usage_update.used`).
    session_tokens: Mutex<SessionTokens>,
    /// Shared allowance cache for the parent driver (populated only if the agent
    /// advertises and emits official quota updates).
    allowance: Arc<AllowanceSlot>,
    /// Verified runtime model & reasoning effort observed from `configOptions`.
    runtime_identity: Arc<Mutex<AcpRuntimeIdentity>>,
    /// Whether the user chose to let the agent run without asking, and it
    /// has no switch of its own in force, so its requests for permission
    /// are answered yes here.
    allow_all: AtomicBool,
    /// Whether the session is held to reading in a mode in which the agent
    /// asks before every tool: its requests to read and to search are
    /// allowed here, once each, and every other is left to be declined.
    allow_reads: AtomicBool,
    /// The commands the agent has said it takes as messages, by name.
    commands: Mutex<Vec<String>>,
}

impl LiveContext for Shared {
    fn context(&self) -> ContextUsage {
        *lock(&self.context)
    }
}

/// Which of two prompts' ends is the turn's. An interrupted turn was
/// cancelled if any of them says so; otherwise a failure outranks an end,
/// which outranks a prompt the agent set aside for a later one.
fn weightier(interrupted: bool, outcome: &Outcome) -> u8 {
    match (outcome, interrupted) {
        (Outcome::Cancelled, true) | (Outcome::Failed(_), false) => 3,
        (Outcome::Failed(_), true) | (Outcome::Completed, false) => 2,
        (Outcome::Completed, true) | (Outcome::Cancelled, false) => 1,
    }
}

impl Shared {
    fn emit(&self, event: Event) {
        let mut fold = lock(&self.fold);
        let last = matches!(event, Event::Finished(_));
        if let Some(events) = &fold.events {
            let _ = events.send(event);
        }
        if last {
            fold.events = None;
            fold.open = 0;
        }
    }

    fn update(&self, update: &Value) {
        match text(Some(update), "sessionUpdate").as_str() {
            "agent_message_chunk" => self.said(update, false),
            "agent_thought_chunk" => self.said(update, true),
            "tool_call" | "tool_call_update" => self.tool(update),
            "config_option_update" => {
                let options = Options::read(update);
                if lock(&self.runtime_identity).record_options(&self.requested_key, &options) {
                    bump_model_identity_revision();
                }
            }
            "usage_update" => {
                let used = update.get("used").and_then(Value::as_u64);
                let size = update.get("size").and_then(Value::as_u64);
                if let Some(used) = used {
                    self.used.store(used, Ordering::Relaxed);
                }
                if used.is_some() || size.is_some() {
                    let snapshot = {
                        let mut ctx = lock(&self.context);
                        if let Some(size) = size
                            && size > 0
                        {
                            ctx.window = Some(size);
                        }
                        if let Some(used) = used {
                            ctx.occupancy = ContextOccupancy::Measured(used);
                        }
                        *ctx
                    };
                    self.emit(Event::Context(snapshot));
                }
                if let Some(size) = size {
                    self.emit(Event::Window(size));
                }
            }
            "quota_update" => {
                if let Some(snapshot) =
                    parse_acp_quota(self.profile.provider, update, now_epoch_ms())
                {
                    self.allowance.set(snapshot);
                }
            }
            "available_commands_update" => {
                let names = update
                    .get("availableCommands")
                    .and_then(Value::as_array)
                    .map(|commands| {
                        commands
                            .iter()
                            .map(|command| text(Some(command), "name"))
                            .map(|name| name.trim_start_matches('/').to_owned())
                            .filter(|name| !name.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                *lock(&self.commands) = names;
            }
            "notice" => {
                if matches!(text(Some(update), "severity").as_str(), "warning" | "error") {
                    let words = [
                        text(Some(update), "title"),
                        text(Some(update), "description"),
                    ]
                    .into_iter()
                    .filter(|words| !words.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                    if !words.is_empty() {
                        self.emit(Event::Notice(words));
                    }
                }
            }
            _ => {}
        }
    }

    fn said(&self, update: &Value, thought: bool) {
        let words = text(update.get("content"), "text");
        if words.is_empty() {
            return;
        }
        let message = text(Some(update), "messageId");
        let event = {
            let mut fold = lock(&self.fold);
            if thought {
                let lead =
                    if !fold.thought.is_empty() && !message.is_empty() && fold.thought != message {
                        "\n\n"
                    } else {
                        ""
                    };
                if !message.is_empty() {
                    fold.thought = message;
                }
                fold.broke = true;
                Event::Thinking(format!("{lead}{words}"))
            } else {
                // A new message starts a new paragraph; an agent that does
                // not number its messages is read by what came between.
                let new = if message.is_empty() {
                    fold.broke
                } else {
                    fold.message != message
                };
                let lead = if fold.spoke && new { "\n\n" } else { "" };
                fold.message = message;
                fold.spoke = true;
                fold.broke = false;
                Event::Text(format!("{lead}{words}"))
            }
        };
        self.emit(event);
    }

    /// A tool call as first reported, a later update to it, or the call a
    /// request for permission is about.
    fn tool(&self, update: &Value) {
        let id = text(Some(update), "toolCallId");
        if id.is_empty() {
            return;
        }
        let mut events = Vec::new();
        {
            let mut fold = lock(&self.fold);
            fold.broke = true;
            let state = fold.tools.entry(id.clone()).or_default();
            let before = state.announced.then(|| state.start(&id));
            state.merge(update);
            let start = state.start(&id);
            // A call is told of again when more is known about it.
            if !state.finished && before.as_ref() != Some(&start) {
                state.announced = true;
                events.push(Event::ToolStarted(start));
            }
            if !state.finished {
                let words = state.words();
                if let Some(more) = words.strip_prefix(state.shown.as_str())
                    && !more.is_empty()
                {
                    events.push(Event::ToolOutput {
                        id: id.clone(),
                        delta: more.to_owned(),
                    });
                }
                state.shown = words;
                let status = text(Some(update), "status");
                if matches!(status.as_str(), "completed" | "failed") {
                    state.finished = true;
                    events.push(Event::ToolFinished(state.end(
                        &id,
                        status == "failed",
                        &self.cwd,
                    )));
                }
            }
        }
        for event in events {
            self.emit(event);
        }
    }

    fn permission(&self, connection: &Connection, request: &Value, params: &Value) {
        let cancelled = json!({"outcome": {"outcome": "cancelled"}});
        let call = params.get("toolCall");
        // The call gets its card even when the request is the first that is
        // heard of it.
        if let Some(call) = call {
            self.tool(call);
        }
        let tool = text(call, "toolCallId");
        let choices = params
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .map(|option| {
                        let kind = text(Some(option), "kind");
                        Choice {
                            id: text(Some(option), "optionId"),
                            label: text(Some(option), "name"),
                            allows: kind.starts_with("allow"),
                            note: match kind.as_str() {
                                "allow_always" => "from now on, without asking".to_owned(),
                                "reject_always" => "from now on".to_owned(),
                                _ => String::new(),
                            },
                            takes_feedback: false,
                        }
                    })
                    .filter(|choice| !choice.id.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // A session that reads by being asked: what only reads or searches
        // is allowed, this once, and nothing is allowed from now on. What a
        // call is, is the agent's own word for it.
        if self.allow_reads.load(Ordering::Acquire) {
            let kind = lock(&self.fold)
                .tools
                .get(&tool)
                .map(|state| state.kind.clone())
                .filter(|kind| !kind.is_empty())
                .unwrap_or_else(|| text(call, "kind"));
            let once = params
                .get("options")
                .and_then(Value::as_array)
                .and_then(|options| {
                    options
                        .iter()
                        .find(|option| text(Some(option), "kind") == "allow_once")
                });
            if matches!(kind.as_str(), "read" | "search" | "think")
                && let Some(option) = once
            {
                let _ = connection.respond(
                    request,
                    json!({"outcome": {"outcome": "selected",
                                       "optionId": text(Some(option), "optionId")}}),
                );
                return;
            }
        }
        // The user's standing answer, when they chose to run the agent
        // without asking: the narrowest yes it offers.
        if self.allow_all.load(Ordering::Acquire)
            && let Some(option) =
                params
                    .get("options")
                    .and_then(Value::as_array)
                    .and_then(|options| {
                        let kind = |wanted: &str| {
                            options
                                .iter()
                                .find(|option| text(Some(option), "kind") == wanted)
                        };
                        kind("allow_once").or_else(|| kind("allow_always"))
                    })
        {
            let _ = connection.respond(
                request,
                json!({"outcome": {"outcome": "selected",
                                   "optionId": text(Some(option), "optionId")}}),
            );
            return;
        }
        let id = format!("permission-{}", request.to_string().trim_matches('"'));
        let (title, detail) = {
            let mut fold = lock(&self.fold);
            // Nobody is in a turn to be asked, or there is nothing to choose.
            if fold.events.is_none() || choices.is_empty() {
                drop(fold);
                let _ = connection.respond(request, cancelled);
                return;
            }
            fold.pending.insert(id.clone(), request.clone());
            fold.tools.get(&tool).map_or_else(
                || ("Allow this?".to_owned(), String::new()),
                |state| {
                    let path = state
                        .path()
                        .map(|path| agents::workspace_path(&path, &self.cwd))
                        .unwrap_or_default();
                    match state.kind.as_str() {
                        "execute" => ("Run this command?".to_owned(), state.command()),
                        "edit" => {
                            let preview = agents::clip_lines(&state.diff(), PREVIEW_LINES);
                            let detail = if preview.is_empty() {
                                path
                            } else {
                                format!("{path}\n\n{preview}")
                            };
                            ("Change this file?".to_owned(), detail)
                        }
                        "delete" => ("Delete this file?".to_owned(), path),
                        "move" => ("Move this file?".to_owned(), path),
                        "read" => ("Read this file?".to_owned(), path),
                        "fetch" => ("Fetch this?".to_owned(), state.title.clone()),
                        _ => {
                            let what = [&state.title, &state.name]
                                .into_iter()
                                .find(|what| !what.is_empty())
                                .map_or("this", String::as_str);
                            let words = state.words();
                            let detail = if !words.is_empty() {
                                words
                            } else if state.input.is_null() {
                                String::new()
                            } else {
                                state.input.to_string()
                            };
                            (format!("Allow {what}?"), detail)
                        }
                    }
                },
            )
        };
        self.emit(Event::Asked(Ask {
            id,
            tool: Some(tool).filter(|tool| !tool.is_empty()),
            title,
            detail,
            kind: AskKind::Approval(choices),
            token: Value::Null,
        }));
    }

    /// Every request for permission still open is answered as the protocol
    /// asks of a turn that is being stopped.
    fn abandon_requests(&self, connection: &Connection) {
        for request in self.withdraw_requests() {
            let _ = connection.respond(&request, json!({"outcome": {"outcome": "cancelled"}}));
        }
    }

    /// Takes back from the user every request for permission still open,
    /// and returns them to be answered. The taking back is said first: once
    /// the agent is told to stop it may end the turn at once, and nothing
    /// said after a turn's end is heard.
    fn withdraw_requests(&self) -> Vec<Value> {
        let pending = std::mem::take(&mut lock(&self.fold).pending);
        pending
            .into_iter()
            .map(|(ask, request)| {
                self.emit(Event::Settled { id: ask });
                request
            })
            .collect()
    }

    fn failure(&self, error: &RpcError) -> Failure {
        let name = self.profile.name;
        let lower = error.message.to_ascii_lowercase();
        if error.code == AUTH_REQUIRED || lower.contains("authentication required") {
            return Failure::new(FailureKind::SignedOut, self.profile.signed_out);
        }
        if [
            "quota",
            "rate limit",
            "resource_exhausted",
            "resource exhausted",
        ]
        .iter()
        .any(|word| lower.contains(word))
        {
            return Failure::new(
                FailureKind::Quota,
                format!(
                    "{name}'s usage allowance is used up. GoshCoder does not switch to another account or to pay-as-you-go on its own. ({})",
                    error.message
                ),
            );
        }
        // No code: the agent is gone, and the message already says so.
        if error.code == 0 {
            Failure::other(error.message.clone())
        } else {
            Failure::other(format!("{name}: {}", error.message))
        }
    }

    /// A prompt was answered: the turn is over when every prompt sent in it
    /// has been.
    fn prompt_answered(&self, answer: &Result<Value, RpcError>, added: bool) {
        let name = self.profile.name;
        let mut notices = Vec::new();
        let outcome = match answer {
            Ok(result) => Some(match text(Some(result), "stopReason").as_str() {
                "cancelled" => Outcome::Cancelled,
                "refusal" => Outcome::Failed(Failure::other(format!(
                    "{name} declined to go on with this request."
                ))),
                "max_tokens" => {
                    notices.push(format!(
                        "{name} stopped at its output limit. Send \"continue\" to go on."
                    ));
                    Outcome::Completed
                }
                "max_turn_requests" => {
                    notices.push(format!(
                        "{name} stopped at its limit of steps for one turn. Send \"continue\" to go on."
                    ));
                    Outcome::Completed
                }
                _ => Outcome::Completed,
            }),
            // A message added to a running turn that the agent would not
            // take does not end the turn it was added to.
            Err(error) if added => {
                notices.push(format!(
                    "{name} did not take the added message: {}",
                    error.message
                ));
                None
            }
            Err(error) => Some(Outcome::Failed(self.failure(error))),
        };
        let turn_tokens = answer
            .as_ref()
            .ok()
            .and_then(|result| result.get("usage"))
            .and_then(parse_acp_turn_tokens);
        let session_tokens = if let Some(turn) = turn_tokens {
            let mut total = lock(&self.session_tokens);
            total.input = total.input.saturating_add(turn.input);
            total.output = total.output.saturating_add(turn.output);
            total.reasoning = total.reasoning.saturating_add(turn.reasoning);
            total.cache_read = total.cache_read.saturating_add(turn.cache_read);
            total.cache_write = total.cache_write.saturating_add(turn.cache_write);
            total.total = total.total.saturating_add(turn.effective_total());
            Some(*total)
        } else {
            None
        };
        let finish = {
            let mut fold = lock(&self.fold);
            fold.open = fold.open.saturating_sub(1);
            if let Some(outcome) = outcome {
                let interrupted = fold.interrupted;
                let keep = fold.outcome.as_ref().is_some_and(|held| {
                    weightier(interrupted, held) >= weightier(interrupted, &outcome)
                });
                if !keep {
                    fold.outcome = Some(outcome);
                }
            }
            if fold.open > 0 || fold.events.is_none() {
                None
            } else {
                let used = self.used.load(Ordering::Relaxed);
                let usage = match turn_tokens {
                    Some(turn) => llm::Usage {
                        input: if turn.input > 0 { turn.input } else { used },
                        output: turn.output,
                        cache_read: turn.cache_read,
                        cache_write: turn.cache_write,
                        total_tokens: if turn.effective_total() > 0 {
                            turn.effective_total()
                        } else {
                            used
                        },
                        reasoning: (turn.reasoning > 0).then_some(turn.reasoning),
                        ..llm::Usage::default()
                    },
                    None => llm::Usage {
                        // What the agent reports is the size of its context,
                        // not what a turn cost.
                        input: used,
                        total_tokens: used,
                        ..llm::Usage::default()
                    },
                };
                Some(Finish {
                    outcome: fold.outcome.take().unwrap_or(Outcome::Completed),
                    usage,
                })
            }
        };
        for notice in notices {
            self.emit(Event::Notice(notice));
        }
        if let Some(finish) = finish {
            // Emit explicit SessionTokens (empty if PromptResponse.usage was absent)
            // so Bridge never mistakes context occupancy (`usage_update.used`) for
            // cumulative session token consumption.
            self.emit(Event::SessionTokens(session_tokens.unwrap_or_default()));
            self.emit(Event::Finished(finish));
        }
    }
}

fn parse_acp_turn_tokens(usage: &Value) -> Option<SessionTokens> {
    let pick = |keys: &[&str]| -> u64 {
        keys.iter()
            .find_map(|key| usage.get(*key).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    let tokens = SessionTokens {
        input: pick(&["inputTokens", "input_tokens"]),
        output: pick(&["outputTokens", "output_tokens"]),
        reasoning: pick(&[
            "thoughtTokens",
            "thought_tokens",
            "reasoningTokens",
            "reasoning_tokens",
        ]),
        cache_read: pick(&["cachedReadTokens", "cached_read_tokens", "cacheReadTokens"]),
        cache_write: pick(&[
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheWriteTokens",
        ]),
        total: pick(&["totalTokens", "total_tokens"]),
    };
    (!tokens.is_empty()).then_some(tokens)
}

/// Parses an official ACP quota status payload (only when an agent explicitly
/// advertises `agentCapabilities.quota` and emits `quota/status` / `quota/status_update`).
pub(crate) fn parse_acp_quota(
    provider: &str,
    payload: &Value,
    now_ms: i64,
) -> Option<AllowanceSnapshot> {
    let parse_window = |obj: &Value, default_label: &str| -> Option<AllowanceWindow> {
        let label = ["label", "name", "window", "windowType", "type"]
            .into_iter()
            .find_map(|k| obj.get(k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_label);
        let reset_val = ["resetsAt", "resets_at", "resetAt", "resetsAtMs"]
            .into_iter()
            .find_map(|k| obj.get(k));
        let resets_at = reset_val.and_then(|v| AllowanceSnapshot::format_reset_value(v, now_ms));
        let resets_at_ms = reset_val.and_then(AllowanceSnapshot::parse_reset_ms);
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let rate_limited = obj
            .get("rateLimited")
            .or_else(|| obj.get("rate_limited"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || matches!(
                status.as_str(),
                "rejected" | "exhausted" | "rate_limited" | "blocked"
            );
        let pool = ["pool", "model", "modelId", "model_id"]
            .into_iter()
            .find_map(|k| obj.get(k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(used) = obj
            .get("usedPercent")
            .or_else(|| obj.get("used_percent"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            return Some(
                AllowanceWindow::from_used_percent(label, used, resets_at, rate_limited)
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool),
            );
        }
        if let Some(rem) = obj
            .get("remainingPercent")
            .or_else(|| obj.get("remaining_percent"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            return Some(
                AllowanceWindow::from_remaining_percent(label, rem, resets_at, rate_limited)
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool),
            );
        }
        if let Some(util) = obj
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            let pct = if util <= 1.0 { util * 100.0 } else { util };
            return Some(
                AllowanceWindow::from_used_percent(label, pct, resets_at, rate_limited)
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool),
            );
        }
        if rate_limited || resets_at.is_some() {
            return Some(AllowanceWindow {
                label: label.to_owned(),
                pool,
                used_percent: None,
                remaining_percent: None,
                resets_at,
                resets_at_ms,
                rate_limited,
            });
        }
        None
    };

    let mut windows = Vec::new();
    if let Some(items) = payload.get("windows").and_then(Value::as_array) {
        for (i, item) in items.iter().enumerate() {
            let fallback = if i == 0 { "window" } else { "secondary" };
            if let Some(window) = parse_window(item, fallback) {
                windows.push(window);
            }
        }
    }
    if windows.is_empty()
        && let Some(window) = parse_window(payload, "allowance")
    {
        windows.push(window);
    }
    if windows.is_empty() {
        return None;
    }
    let plan_label = ["plan", "planLabel", "planType", "tier"]
        .into_iter()
        .find_map(|k| payload.get(k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(AllowanceSnapshot {
        provider: provider.to_owned(),
        auth_scope: provider.to_owned(),
        kind: AllowanceKind::Reported,
        plan_label,
        windows,
        note: None,
        fetched_at_ms: now_ms,
        stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
    })
}

/// Sends one prompt; its answer is the end of the turn (or of its part in
/// it).
fn prompt(
    connection: &Connection,
    shared: &Arc<Shared>,
    words: &str,
    images: &[llm::ImageContent],
    added: bool,
) -> Result<(), Failure> {
    lock(&shared.fold).open += 1;
    let answered = Arc::clone(shared);
    // The words, then each picture as the protocol's `image` block.
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !words.is_empty() || images.is_empty() {
        blocks.push(json!({"type": "text", "text": words}));
    }
    blocks.extend(
        images
            .iter()
            .map(|image| json!({"type": "image", "mimeType": image.mime_type, "data": image.data})),
    );
    let sent = connection.send(
        "session/prompt",
        json!({
            "sessionId": shared.session,
            "prompt": blocks,
        }),
        move |answer| answered.prompt_answered(&answer, added),
    );
    if sent.is_err() {
        let mut fold = lock(&shared.fold);
        fold.open = fold.open.saturating_sub(1);
    }
    sent
}

// ---------------------------------------------------------------------------
// The running agent

#[derive(Clone, Copy, Default)]
struct Capabilities {
    load: bool,
    resume: bool,
    close: bool,
    system_prompt: bool,
    /// Whether a prompt may carry pictures (`promptCapabilities.image`).
    images: bool,
    /// Whether the agent names the profile's vendor in what it says it can
    /// do, and so knows the vendor's members of `_meta`.
    vendor: bool,
    /// Whether a session may be given MCP servers reached over HTTP, and
    /// over SSE (`mcpCapabilities`). One that is a program always may.
    mcp_http: bool,
    mcp_sse: bool,
    /// Whether the agent officially advertises `agentCapabilities.quota`
    /// (`quota/status` and `quota/status_update`).
    quota: bool,
}

/// The user's MCP servers in the protocol's shape, for an agent that can
/// do what `capabilities` say, and the ones it cannot be given with why.
fn mcp_servers(
    servers: &[agents::McpServer],
    capabilities: Capabilities,
    cwd: &Path,
) -> (Vec<Value>, Vec<String>) {
    use crate::mcp_config::Transport;
    let pairs = |pairs: &BTreeMap<String, String>| {
        pairs
            .iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect::<Vec<_>>()
    };
    let mut given = Vec::new();
    let mut left_out = Vec::new();
    for server in servers {
        let name = &server.name;
        match &server.transport {
            // The protocol has a command, its arguments and its
            // environment, and nowhere to say where it runs.
            Transport::Stdio { cwd: Some(_), .. } => left_out.push(format!(
                "{name} (it is set to run in a directory of its own, which this agent cannot be told)"
            )),
            Transport::Stdio {
                command, args, env, ..
            } => given.push(json!({
                "name": name,
                // The protocol asks for the program's path.
                "command": crate::mcp_client::resolve_program(command, env, cwd)
                    .map_or_else(|_| command.clone(), |path| path.to_string_lossy().into_owned()),
                "args": args,
                "env": pairs(env),
            })),
            Transport::Http { url, headers } if capabilities.mcp_http => given.push(json!({
                "type": "http", "name": name, "url": url, "headers": pairs(headers),
            })),
            Transport::Sse { url, headers } if capabilities.mcp_sse => given.push(json!({
                "type": "sse", "name": name, "url": url, "headers": pairs(headers),
            })),
            Transport::Http { .. } => {
                left_out.push(format!("{name} (it takes no servers reached over HTTP)"));
            }
            Transport::Sse { .. } => {
                left_out.push(format!("{name} (it takes no servers reached over SSE)"));
            }
        }
    }
    (given, left_out)
}

/// Every session of one agent process.
struct Hub {
    provider: &'static str,
    sessions: Mutex<BTreeMap<String, Arc<Shared>>>,
    /// What an agent said of a session's state before the session was
    /// known here: an agent may list its commands or its usage the moment
    /// a session exists, ahead of this side learning the session's id from
    /// the answer that created it. Kept, a few, until the session is.
    early: Mutex<Vec<(String, Value)>>,
    allowance: Arc<AllowanceSlot>,
}

/// The most early updates kept.
const EARLY_UPDATES: usize = 32;

impl Hub {
    fn session(&self, params: &Value) -> Option<Arc<Shared>> {
        lock(&self.sessions)
            .get(&text(Some(params), "sessionId"))
            .cloned()
    }

    fn receive(&self, connection: &Connection, incoming: Incoming<'_>) {
        match incoming {
            Incoming::Notification {
                method: "session/update",
                params,
            } => {
                let Some(update) = params.get("update") else {
                    return;
                };
                // Looked up and, if unknown, kept under one lock, so that a
                // session registering meanwhile misses nothing.
                let sessions = lock(&self.sessions);
                match sessions.get(&text(Some(params), "sessionId")).cloned() {
                    Some(shared) => {
                        drop(sessions);
                        shared.update(update);
                    }
                    // Only what describes the session: what was said in a
                    // conversation being replayed is GoshCoder's already.
                    None if matches!(
                        text(Some(update), "sessionUpdate").as_str(),
                        "available_commands_update" | "usage_update"
                    ) =>
                    {
                        let mut early = lock(&self.early);
                        if early.len() >= EARLY_UPDATES {
                            early.remove(0);
                        }
                        early.push((text(Some(params), "sessionId"), update.clone()));
                    }
                    None => {}
                }
            }
            Incoming::Notification {
                method: "quota/status_update",
                params,
            } => {
                if let Some(snapshot) = parse_acp_quota(self.provider, params, now_epoch_ms()) {
                    self.allowance.set(snapshot);
                }
            }
            Incoming::Request {
                id,
                method: "session/request_permission",
                params,
            } => match self.session(params) {
                Some(shared) => shared.permission(connection, id, params),
                None => {
                    let _ = connection.respond(id, json!({"outcome": {"outcome": "cancelled"}}));
                }
            },
            // The optional client services (files, terminals, forms) were
            // not offered.
            Incoming::Request { id, method, .. } => {
                let _ = connection.refuse(id, &format!("GoshCoder does not serve `{method}`."));
            }
            Incoming::Notification { .. } => {}
        }
    }

    fn lost(&self, failure: &Failure) {
        for shared in lock(&self.sessions).values() {
            shared.emit(Event::Finished(Finish::failed(failure.clone())));
        }
    }
}

struct Agent {
    connection: Arc<Connection>,
    hub: Arc<Hub>,
    capabilities: Capabilities,
}

/// An agent that speaks the Agent Client Protocol on its standard streams.
pub struct AcpDriver {
    runs: Arc<Runs>,
}

/// What the driver and its sessions share: how the agent is started, and
/// the runs of it there are.
struct Runs {
    profile: Profile,
    launcher: Launcher,
    /// Starts the agent so that it approves every step itself, where it has
    /// a way to be started so. That holds for every session of the run, so
    /// it serves only work the user chose to run with full permissions.
    /// Without one, that work shares the ordinary run and its requests for
    /// permission are answered yes here.
    approving_launcher: Option<Launcher>,
    /// Starts the agent unable to change anything, where it has a way to
    /// be started so: the run for consultations and for planning.
    reading_launcher: Option<Launcher>,
    asking: Mutex<Option<Arc<Agent>>>,
    approving: Mutex<Option<Arc<Agent>>>,
    reading: Mutex<Option<Arc<Agent>>>,
    openings: agents::Openings,
    notes: OnceLock<agents::ModelNotes>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<AcpRuntimeIdentity>>,
}

/// Which run of the agent serves a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Serving {
    /// The agent as it ordinarily runs: it asks, by its own rules.
    Asking,
    /// Started to approve every step itself.
    Approving,
    /// Started unable to change anything.
    Reading,
}

impl AcpDriver {
    /// The driver for the `agy` program on this computer.
    pub fn antigravity(lookup: agents::Lookup) -> Self {
        Self::installed(ANTIGRAVITY, lookup)
    }

    /// The driver for the program of `profile` on this computer.
    pub fn installed(profile: Profile, lookup: agents::Lookup) -> Self {
        let start = |arguments: &'static [&'static str]| -> Launcher {
            let lookup = Arc::clone(&lookup);
            Arc::new(move || {
                let binary = profile.find(|name| lookup(name)).ok_or_else(|| {
                    Failure::new(FailureKind::NotInstalled, profile.not_installed)
                })?;
                agents_rpc::spawn(&binary, arguments, profile.name, profile.not_installed)
            })
        };
        let approving = match profile.full {
            Full::Launch(arguments) => Some(start(arguments)),
            Full::Answered | Full::Preset { .. } | Full::Mode(_) => None,
        };
        let reading = (!profile.reading.is_empty()).then(|| start(profile.reading));
        Self::with_runs(profile, start(profile.arguments), approving, reading)
    }

    /// A driver whose agent has no way to be started approving its own
    /// steps: with full permissions its requests are answered yes here.
    pub fn with_launcher(profile: Profile, launcher: Launcher) -> Self {
        Self::with_launchers(profile, launcher, None)
    }

    /// A driver with a second way to start the agent, in which it approves
    /// every step itself.
    pub fn with_launchers(
        profile: Profile,
        launcher: Launcher,
        approving: Option<Launcher>,
    ) -> Self {
        Self::with_runs(profile, launcher, approving, None)
    }

    /// A driver with every way there is to start the agent: as it
    /// ordinarily runs, approving every step itself, and unable to change
    /// anything.
    pub fn with_runs(
        profile: Profile,
        launcher: Launcher,
        approving: Option<Launcher>,
        reading: Option<Launcher>,
    ) -> Self {
        Self {
            runs: Arc::new(Runs {
                profile,
                launcher,
                approving_launcher: approving,
                reading_launcher: reading,
                asking: Mutex::new(None),
                approving: Mutex::new(None),
                reading: Mutex::new(None),
                openings: agents::Openings::default(),
                notes: OnceLock::new(),
                allowance: Arc::new(AllowanceSlot::default()),
                runtime_identity: Arc::new(Mutex::new(AcpRuntimeIdentity::default())),
            }),
        }
    }

    /// Tells `notes` the models the agent lists, each time a session opens.
    #[must_use]
    pub fn noting(self, notes: agents::ModelNotes) -> Self {
        let _ = self.runs.notes.set(notes);
        self
    }
}

impl Runs {
    /// The run that serves a session of this kind. A consultation, and
    /// work that may only read, go to the run that cannot change anything
    /// where there is one; work with full permissions to the run that
    /// approves its own steps where there is one; everything else, and
    /// those two where the agent has no such way to be started, to the
    /// ordinary run.
    fn serves(&self, role: Role, permissions: Permissions) -> Serving {
        let reads = role == Role::Consult || permissions == Permissions::ReadOnly;
        if reads && self.reading_launcher.is_some() {
            Serving::Reading
        } else if !reads && permissions == Permissions::Full && self.approving_launcher.is_some() {
            Serving::Approving
        } else {
            Serving::Asking
        }
    }

    /// The running agent of the kind asked for, started and greeted if
    /// there is none.
    fn agent(&self, serving: Serving) -> Result<Arc<Agent>, Failure> {
        let name = self.profile.name;
        let (slot, launcher) = match serving {
            Serving::Approving => (
                &self.approving,
                self.approving_launcher.as_ref().unwrap_or(&self.launcher),
            ),
            Serving::Reading => (
                &self.reading,
                self.reading_launcher.as_ref().unwrap_or(&self.launcher),
            ),
            Serving::Asking => (&self.asking, &self.launcher),
        };
        let mut slot = lock(slot);
        if let Some(agent) = slot.as_ref()
            && agent.connection.alive()
        {
            return Ok(Arc::clone(agent));
        }
        let hub = Arc::new(Hub {
            provider: self.profile.provider,
            sessions: Mutex::new(BTreeMap::new()),
            early: Mutex::new(Vec::new()),
            allowance: Arc::clone(&self.allowance),
        });
        let handler: Handler = {
            let hub = Arc::clone(&hub);
            Arc::new(move |connection, incoming| hub.receive(connection, incoming))
        };
        let lost: Lost = {
            let hub = Arc::clone(&hub);
            Arc::new(move |failure| hub.lost(failure))
        };
        let connection = Connection::start(launcher()?, name, true, handler, lost);
        let greeted = connection
            .call(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    // The agent reads, writes and runs things itself.
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false,
                    },
                    "clientInfo": {
                        "name": "goshcoder",
                        "title": "GoshCoder",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                START_TIMEOUT,
            )
            .and_then(|answer| answer.map_err(|error| error.failure(name, "start a connection")))
            .and_then(|answer| {
                let version = answer.get("protocolVersion").and_then(Value::as_u64);
                if version == Some(PROTOCOL_VERSION) {
                    Ok(answer)
                } else {
                    Err(Failure::protocol(format!(
                        "{name} speaks version {} of the Agent Client Protocol; GoshCoder speaks version {PROTOCOL_VERSION}.",
                        version.map_or_else(|| "?".to_owned(), |version| version.to_string())
                    )))
                }
            });
        let answer = match greeted {
            Ok(answer) => answer,
            Err(failure) => {
                drop(slot);
                connection.stop();
                return Err(failure);
            }
        };
        let offered = answer.get("agentCapabilities");
        let sessions = offered.and_then(|offered| offered.get("sessionCapabilities"));
        let has = |name: &str| {
            sessions
                .and_then(|sessions| sessions.get(name))
                .is_some_and(|capability| !capability.is_null())
        };
        let takes = |transport: &str| {
            offered
                .and_then(|offered| offered.get("mcpCapabilities"))
                .and_then(|servers| servers.get(transport))
                .and_then(Value::as_bool)
                == Some(true)
        };
        let quota = offered
            .and_then(|offered| offered.get("quota"))
            .is_some_and(|capability| !capability.is_null() && capability.as_bool() != Some(false));
        let agent = Arc::new(Agent {
            connection,
            hub,
            capabilities: Capabilities {
                load: offered
                    .and_then(|offered| offered.get("loadSession"))
                    .and_then(Value::as_bool)
                    == Some(true),
                resume: has("resume"),
                close: has("close"),
                system_prompt: has("systemPrompt"),
                images: offered
                    .and_then(|offered| offered.get("promptCapabilities"))
                    .and_then(|prompts| prompts.get("image"))
                    .and_then(Value::as_bool)
                    == Some(true),
                vendor: match self.profile.full {
                    Full::Preset { vendor, .. } => offered
                        .and_then(|offered| offered.get("_meta"))
                        .and_then(|meta| meta.get(vendor))
                        .is_some_and(|known| !known.is_null()),
                    Full::Answered | Full::Launch(_) | Full::Mode(_) => false,
                },
                mcp_http: takes("http"),
                mcp_sse: takes("sse"),
                quota,
            },
        });
        if quota {
            let conn = Arc::clone(&agent.connection);
            let allowance = Arc::clone(&self.allowance);
            let provider = self.profile.provider;
            let rev = allowance.revision();
            thread::spawn(move || {
                if let Ok(Ok(payload)) =
                    conn.call("quota/status", json!({}), Duration::from_secs(5))
                    && let Some(snapshot) = parse_acp_quota(provider, &payload, now_epoch_ms())
                {
                    allowance.set_if_unchanged(rev, snapshot);
                }
            });
        }
        *slot = Some(Arc::clone(&agent));
        Ok(agent)
    }

    /// Starts a session, or continues one, in the run of the agent that
    /// serves what the session may do.
    fn open(self: &Arc<Self>, spec: &Spec) -> Result<AcpSession, Failure> {
        let _opening = self.openings.begin();
        let name = self.profile.name;
        let serving = self.serves(spec.role, spec.permissions);
        let agent = self.agent(serving)?;
        let profile = self.profile;
        let refused = |error: RpcError, doing: &str| {
            if error.code == AUTH_REQUIRED {
                Failure::new(FailureKind::SignedOut, profile.signed_out)
            } else {
                error.failure(name, doing)
            }
        };
        let cwd = std::path::absolute(&spec.cwd).unwrap_or_else(|_| spec.cwd.clone());
        let requested_key = normalize_requested_model_key(&spec.model);
        // The user's own servers, for work that may act; what this agent
        // cannot be given is left out, and the user told.
        let (servers, left_out) = mcp_servers(&spec.mcp_servers, agent.capabilities, &cwd);
        let mut params = json!({"cwd": cwd.to_string_lossy(), "mcpServers": servers});
        // Full permissions as the agent's own preset, asked for with the
        // session, where that is how it takes them and it says it knows how.
        let preset = match profile.full {
            Full::Preset { vendor, key, value }
                if agent.capabilities.vendor
                    && spec.role == Role::Coding
                    && spec.permissions == Permissions::Full =>
            {
                params["_meta"] = json!({vendor: {key: [value]}});
                true
            }
            _ => false,
        };
        let mut instructions = spec.instructions.trim().to_owned();
        if !instructions.is_empty() && spec.role == Role::Consult {
            instructions.push_str(agents::READ_ONLY_RULE);
        }
        // Standing instructions go where the agent takes them, when it says
        // it does; otherwise with the first message.
        if agent.capabilities.system_prompt && !instructions.is_empty() {
            params["systemPrompt"] = json!({
                "mode": "append",
                "content": [{"type": "text", "text": instructions}],
            });
            instructions.clear();
        }
        let (session, answer) = match &spec.resume {
            Some(session) => {
                let method = if agent.capabilities.resume {
                    "session/resume"
                } else if agent.capabilities.load {
                    // The conversation is replayed to a session that is not
                    // listening yet: GoshCoder has its own record of it.
                    "session/load"
                } else {
                    return Err(Failure::other(format!(
                        "{name} cannot continue an earlier session."
                    )));
                };
                params["sessionId"] = json!(session);
                let answer = agent
                    .connection
                    .call(method, params, START_TIMEOUT)?
                    .map_err(|error| refused(error, "continue the session"))?;
                (session.clone(), answer)
            }
            None => {
                let answer = agent
                    .connection
                    .call("session/new", params, START_TIMEOUT)?
                    .map_err(|error| refused(error, "start a session"))?;
                (text(Some(&answer), "sessionId"), answer)
            }
        };
        if session.is_empty() {
            return Err(Failure::protocol(format!(
                "{name} started a session without saying which."
            )));
        }
        let shared = Arc::new(Shared {
            session: session.clone(),
            requested_key: requested_key.clone(),
            cwd: cwd.clone(),
            profile,
            fold: Mutex::new(Fold::default()),
            used: AtomicU64::new(0),
            context: Mutex::new(ContextUsage::default()),
            session_tokens: Mutex::new(SessionTokens::default()),
            allowance: Arc::clone(&self.allowance),
            runtime_identity: Arc::clone(&self.runtime_identity),
            allow_all: AtomicBool::new(false),
            allow_reads: AtomicBool::new(false),
            commands: Mutex::new(Vec::new()),
        });
        // Registered, and told what the agent said of it before it was.
        let early = {
            let mut sessions = lock(&agent.hub.sessions);
            sessions.insert(session.clone(), Arc::clone(&shared));
            let mut early = lock(&agent.hub.early);
            let (mine, others) = std::mem::take(&mut *early)
                .into_iter()
                .partition::<Vec<_>, _>(|(of, _)| *of == session);
            *early = others;
            mine
        };
        for (_, update) in early {
            shared.update(&update);
        }
        let options = Options::read(&answer);
        if lock(&self.runtime_identity).record_options(&requested_key, &options) {
            bump_model_identity_revision();
        }
        // The mode the agent put the session in, to go back to.
        let initial_mode = options
            .select("mode")
            .map(|select| select.current.clone())
            .filter(|mode| !mode.is_empty());
        let initial_legacy_mode =
            Some(text(answer.get("modes"), "currentModeId")).filter(|mode| !mode.is_empty());
        let mut session = AcpSession {
            runs: Arc::clone(self),
            spec: Spec {
                resume: None,
                instructions: String::new(),
                ..spec.clone()
            },
            serving,
            preset,
            held: false,
            approving_all: false,
            left_out,
            agent,
            shared,
            options,
            instructions,
            initial_mode,
            legacy_mode: initial_legacy_mode.clone(),
            initial_legacy_mode,
        };
        if let Some(notes) = self.notes.get() {
            notes(profile.provider, &session.options.models());
        }
        if let Err(failure) = session.configure(spec) {
            session.close();
            return Err(failure);
        }
        Ok(session)
    }

    fn running_quota_agent(&self) -> Option<Arc<Agent>> {
        for slot in [&self.asking, &self.approving, &self.reading] {
            if let Some(agent) = lock(slot).as_ref()
                && agent.connection.alive()
                && agent.capabilities.quota
            {
                return Some(Arc::clone(agent));
            }
        }
        None
    }
}

impl Driver for AcpDriver {
    fn provider(&self) -> &'static str {
        self.runs.profile.provider
    }

    fn prefix(&self) -> &'static str {
        self.runs.profile.prefix
    }

    fn name(&self) -> &'static str {
        self.runs.profile.name
    }

    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
        Ok(Box::new(self.runs.open(spec)?))
    }

    fn rest(&self) {
        let runs = &self.runs;
        let mut to_stop = Vec::new();
        runs.openings.unless_opening(|| {
            for slot in [&runs.asking, &runs.approving, &runs.reading] {
                let mut slot = lock(slot);
                if let Some(agent) = slot.as_ref()
                    && lock(&agent.hub.sessions).is_empty()
                    && let Some(taken) = slot.take()
                {
                    to_stop.push(taken);
                }
            }
        });
        for agent in to_stop {
            agent.connection.stop();
        }
    }

    fn compaction_takes_instructions(&self) -> bool {
        self.runs.profile.compact.is_some()
    }

    /// `session/new`, `session/load` and `session/resume` all take them.
    fn takes_mcp_servers(&self) -> bool {
        true
    }

    fn allowance(&self) -> Option<AllowanceSnapshot> {
        self.runs.allowance.get()
    }

    fn supports_allowance_refresh(&self) -> bool {
        self.runs.running_quota_agent().is_some()
    }

    fn refresh_allowance(
        &self,
        cancel: &crate::agent::CancellationToken,
    ) -> Option<AllowanceSnapshot> {
        if cancel.is_cancelled() {
            return None;
        }
        // Only query an already-running agent that explicitly advertised
        // `agentCapabilities.quota`; never spawn a subprocess just to poll.
        let agent = self.runs.running_quota_agent()?;
        let rev = self.runs.allowance.revision();
        let payload = agent
            .connection
            .call("quota/status", json!({}), Duration::from_secs(5))
            .ok()?
            .ok()?;
        if cancel.is_cancelled() {
            return None;
        }
        if let Some(snapshot) =
            parse_acp_quota(self.runs.profile.provider, &payload, now_epoch_ms())
        {
            self.runs.allowance.set_if_unchanged(rev, snapshot);
        }
        self.runs.allowance.get()
    }

    fn clear_allowance(&self) {
        self.runs.allowance.clear();
    }

    fn resolve_model_identity(
        &self,
        requested_model: &str,
        cwd: Option<&Path>,
    ) -> ResolvedAgentIdentity {
        let req_key = normalize_requested_model_key(requested_model);
        let cfg = resolve_agent_model_identity(self.runs.profile.provider, requested_model, cwd);
        let rt = lock(&self.runs.runtime_identity);
        if let Some((verified_id, official_display_name, eff_effort)) =
            rt.by_requested.get(&req_key)
        {
            return ResolvedAgentIdentity {
                requested_id: cfg.requested_id,
                resolved_id: Some(verified_id.clone()),
                official_display_name: official_display_name.clone(),
                source: ModelIdentitySource::VerifiedRuntime,
                billing_detail: None,
                effective_effort: eff_effort.clone(),
                effort_clamped_from: None,
            };
        }
        cfg
    }
}

struct AcpSession {
    runs: Arc<Runs>,
    /// What the session was opened for, to open it again elsewhere.
    spec: Spec,
    /// The run of the agent that serves it.
    serving: Serving,
    /// Whether it was opened with the agent's preset for full permissions.
    preset: bool,
    /// Whether the agent itself holds the session to reading: its run
    /// cannot change anything, or it is in the agent's planning mode.
    held: bool,
    /// Whether it was last put in the agent's own mode for allowing
    /// everything.
    approving_all: bool,
    /// The MCP servers of the user's it was not given, each with why.
    left_out: Vec<String>,
    agent: Arc<Agent>,
    shared: Arc<Shared>,
    options: Options,
    /// Sent with the first message, then dropped.
    instructions: String,
    /// The mode the session began in, by the agent's picker and by its
    /// older list of modes, and the mode last set in that list.
    initial_mode: Option<String>,
    initial_legacy_mode: Option<String>,
    legacy_mode: Option<String>,
}

impl AcpSession {
    fn set(&mut self, category: &str, value: &str) -> Result<(), Failure> {
        let Some(select) = self.options.select(category).cloned() else {
            return Ok(());
        };
        if select.current == value {
            return Ok(());
        }
        let answer = self.agent.connection.request(
            "session/set_config_option",
            json!({
                "sessionId": self.shared.session,
                "configId": select.id,
                "value": value,
            }),
            REQUEST_TIMEOUT,
        )?;
        // The answer lists every option again: one choice can change what
        // another offers.
        let listed = Options::read(&answer);
        if listed.selects.is_empty() {
            if let Some(held) = self
                .options
                .selects
                .iter_mut()
                .find(|held| held.id == select.id)
            {
                value.clone_into(&mut held.current);
            }
        } else {
            self.options.selects = listed.selects;
        }
        if lock(&self.runs.runtime_identity)
            .record_options(&self.shared.requested_key, &self.options)
        {
            bump_model_identity_revision();
        }
        Ok(())
    }

    /// The model the session was asked for, and for a consultation the
    /// agent's planning mode, in which it changes nothing.
    fn configure(&mut self, spec: &Spec) -> Result<(), Failure> {
        let name = self.shared.profile.name;
        if let Some(model) = spec.model_choice() {
            let Some(select) = self.options.select("model") else {
                return Err(Failure::other(format!(
                    "{name} does not let its model be chosen from outside. Use its default model, and choose in {name} itself."
                )));
            };
            let Some(value) = Options::value_of(select, &[model]) else {
                let offered = select
                    .values
                    .iter()
                    .map(|(value, _)| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(Failure::other(format!(
                    "{name} does not offer a model called {model}. It offers: {offered}."
                )));
            };
            self.set("model", &value)?;
        }
        self.apply(match spec.role {
            Role::Consult => Permissions::ReadOnly,
            Role::Coding => spec.permissions,
        })
    }

    /// Puts the session in the agent's mode for what it may do without
    /// asking. Read-only is the first of its reading modes it lists (an
    /// agent that lists none is still held back: every request for
    /// permission is then declined by the caller). Full permissions are the
    /// agent's own mode for them where that is how it takes them, and a
    /// session that does not offer that mode is refused the work rather
    /// than given less; an agent with no switch of its own in force has
    /// each request it makes answered yes here. Otherwise the mode the
    /// session began in is put back.
    fn apply(&mut self, permissions: Permissions) -> Result<(), Failure> {
        let profile = self.shared.profile;
        let named = |names: &[&str], id: &str, name: &str| {
            names
                .iter()
                .any(|wanted| plain(id) == plain(wanted) || plain(name) == plain(wanted))
        };
        let mode_called = |options: &Options, names: &[&str]| {
            options
                .select("mode")
                .and_then(|select| Options::value_of(select, names))
        };
        let legacy_called = |options: &Options, names: &[&str]| {
            options
                .modes
                .iter()
                .find(|(id, name)| named(names, id, name))
                .map(|(id, _)| id.clone())
        };
        // The agent's mode for looking without touching.
        let reading = mode_called(&self.options, profile.reading_modes);
        let legacy_reading = legacy_called(&self.options, profile.reading_modes);
        // Its mode for allowing everything, where it has one.
        let full_names: &[&str] = match profile.full {
            Full::Mode(names) if permissions == Permissions::Full => names,
            _ => &[],
        };
        let full = mode_called(&self.options, full_names);
        let legacy_full = legacy_called(&self.options, full_names);
        let own_mode = !full_names.is_empty();
        if own_mode && full.is_none() && legacy_full.is_none() {
            return Err(Failure::other(format!(
                "{name} did not offer its mode for allowing everything ({wanted}) in this session, so the work was not started with anything less. Its own settings may have turned that mode off. `/permissions ask` runs {name} as it ordinarily runs.",
                name = profile.name,
                wanted = full_names.join(", "),
            )));
        }
        // Answered here only where no switch of the agent's own is in
        // force: what an agent still asks under its own switch is its
        // doing, and is put to the user.
        self.shared.allow_all.store(
            permissions == Permissions::Full
                && self.serving != Serving::Approving
                && !self.preset
                && !own_mode,
            Ordering::Release,
        );
        let reads =
            permissions == Permissions::ReadOnly && (reading.is_some() || legacy_reading.is_some());
        self.shared
            .allow_reads
            .store(reads && profile.reads_by_asking, Ordering::Release);
        self.held = self.serving == Serving::Reading || reads;
        // The mode the session began in is the agent's own setting. It is
        // gone back to unless it is a planning mode, which is no mode to
        // work in; a mode that asks before every tool is one to work in,
        // and is the user's to have chosen.
        let planning = reading.clone().filter(|_| !profile.reads_by_asking);
        let wanted = match permissions {
            Permissions::ReadOnly => reading.clone(),
            Permissions::Full if own_mode => full.clone(),
            Permissions::Ask | Permissions::Full => self
                .initial_mode
                .clone()
                .filter(|mode| Some(mode) != planning.as_ref())
                .or_else(|| {
                    let select = self.options.select("mode")?;
                    Options::value_of(select, &["default"]).or_else(|| {
                        select
                            .values
                            .iter()
                            .map(|(value, _)| value.clone())
                            .find(|value| Some(value) != planning.as_ref())
                    })
                }),
        };
        if let Some(value) = wanted {
            let set = self.set("mode", &value);
            return self.mode_was_set(set, permissions, own_mode);
        }
        // The older way of listing modes.
        let legacy_planning = legacy_reading.clone().filter(|_| !profile.reads_by_asking);
        let mode = match permissions {
            Permissions::ReadOnly => legacy_reading,
            Permissions::Full if own_mode => legacy_full,
            Permissions::Ask | Permissions::Full => self
                .initial_legacy_mode
                .clone()
                .filter(|mode| Some(mode) != legacy_planning.as_ref())
                .or_else(|| {
                    self.options
                        .modes
                        .iter()
                        .map(|(id, _)| id.clone())
                        .find(|id| Some(id) != legacy_planning.as_ref())
                }),
        };
        if let Some(mode) = mode.filter(|mode| Some(mode) != self.legacy_mode.as_ref()) {
            let set = self.agent.connection.request(
                "session/set_mode",
                json!({"sessionId": self.shared.session, "modeId": mode}),
                REQUEST_TIMEOUT,
            );
            let set = set.map(|_| self.legacy_mode = Some(mode));
            return self.mode_was_set(set, permissions, own_mode);
        }
        Ok(())
    }

    /// Settles what a refused change of mode means. A lesser mode than the
    /// one for allowing everything is not what was asked for; an agent still
    /// allowing everything cannot be said to ask; and one that did not enter
    /// its reading mode is not held to reading.
    fn mode_was_set(
        &mut self,
        set: Result<(), Failure>,
        permissions: Permissions,
        own_mode: bool,
    ) -> Result<(), Failure> {
        let Err(failure) = set else {
            self.approving_all = own_mode;
            return Ok(());
        };
        if permissions == Permissions::ReadOnly {
            self.held = self.serving == Serving::Reading;
            self.shared.allow_reads.store(false, Ordering::Release);
        }
        if own_mode || self.approving_all {
            return Err(failure);
        }
        Ok(())
    }

    fn set_effort(&mut self, effort: &str) {
        // The protocol's category for it, or the ids agents give it.
        let Some(option) = [
            "thought_level",
            "effortLevel",
            "effort",
            "reasoning_effort",
            "thinking",
        ]
        .into_iter()
        .find(|option| self.options.select(option).is_some()) else {
            return;
        };
        let value = self
            .options
            .select(option)
            .and_then(|select| Options::value_of(select, effort_names(effort)));
        if let Some(value) = value {
            // A level the agent will not take leaves the one it has.
            let _ = self.set(option, &value);
        }
    }
}

impl Session for AcpSession {
    fn id(&self) -> String {
        self.shared.session.clone()
    }

    fn send(&mut self, message: &str, effort: &str) -> Result<Running, Failure> {
        self.send_with(message, &[], effort)
    }

    /// Only an agent that says its prompts take pictures is sent any.
    fn takes_images(&self) -> bool {
        self.agent.capabilities.images
    }

    /// Held by a run that cannot change anything or by a mode for reading;
    /// or, with every request it makes declined, by its own habit of asking
    /// before it changes anything.
    fn holds_to_reading(&self) -> bool {
        let profile = self.shared.profile;
        self.serving == Serving::Reading
            || (self.held && profile.reading_holds)
            || profile.asks_before_changing
    }

    fn send_with(
        &mut self,
        message: &str,
        images: &[llm::ImageContent],
        effort: &str,
    ) -> Result<Running, Failure> {
        let mut words = message.to_owned();
        let instructions = std::mem::take(&mut self.instructions);
        if !instructions.is_empty() {
            words = format!("{instructions}\n\n---\n\n{words}");
        }
        self.set_effort(effort);
        let (events, receiver) = mpsc::channel();
        *lock(&self.shared.fold) = Fold {
            events: Some(events),
            ..Fold::default()
        };
        if let Err(failure) = prompt(&self.agent.connection, &self.shared, &words, images, false) {
            lock(&self.shared.fold).events = None;
            return Err(failure);
        }
        Ok(Running {
            events: receiver,
            control: Arc::new(AcpControl {
                connection: Arc::clone(&self.agent.connection),
                shared: Arc::clone(&self.shared),
            }),
        })
    }

    fn set_permissions(&mut self, permissions: Permissions) -> Result<bool, Failure> {
        let servers = self.spec.mcp_servers.clone();
        self.set_permissions_with(permissions, &servers)
    }

    fn mcp_left_out(&self) -> Vec<String> {
        self.left_out.clone()
    }

    fn set_permissions_with(
        &mut self,
        permissions: Permissions,
        servers: &[agents::McpServer],
    ) -> Result<bool, Failure> {
        let preset = self.agent.capabilities.vendor
            && matches!(self.runs.profile.full, Full::Preset { .. })
            && self.spec.role == Role::Coding
            && permissions == Permissions::Full;
        if self.runs.serves(self.spec.role, permissions) == self.serving
            && preset == self.preset
            && servers == self.spec.mcp_servers
        {
            self.apply(permissions)?;
            self.spec.permissions = permissions;
            return Ok(true);
        }
        // Whether the agent approves its own steps is settled when it is
        // started, for every session of that run, or when the session is
        // opened, and so are the MCP servers a session has. The session is
        // left where it is and continued in the run, with the preset and
        // the servers, that does what is wanted.
        let spec = Spec {
            permissions,
            resume: Some(self.id()),
            mcp_servers: servers.to_vec(),
            ..self.spec.clone()
        };
        self.leave(true);
        match self.runs.open(&spec) {
            Ok(mut moved) => {
                // What was to go with the first message still does.
                moved.instructions = std::mem::take(&mut self.instructions);
                *self = moved;
                Ok(true)
            }
            // It cannot be continued there: the caller opens another.
            Err(_) => Ok(false),
        }
    }

    /// An agent that takes commands as messages compacts with its own, when
    /// it has listed it; the command is the whole of that turn.
    fn compact(&mut self, instructions: &str) -> Result<Option<Running>, Failure> {
        let Some(command) = self.runs.profile.compact else {
            return Ok(None);
        };
        let name = command.trim_start_matches('/');
        if !lock(&self.shared.commands)
            .iter()
            .any(|known| known == name)
        {
            return Ok(None);
        }
        // One line: the command ends where the line does.
        let instructions = instructions
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let message = if instructions.is_empty() {
            command.to_owned()
        } else {
            format!("{command} {instructions}")
        };
        let (events, receiver) = mpsc::channel();
        *lock(&self.shared.fold) = Fold {
            events: Some(events),
            ..Fold::default()
        };
        if let Err(failure) = prompt(&self.agent.connection, &self.shared, &message, &[], false) {
            lock(&self.shared.fold).events = None;
            return Err(failure);
        }
        let snapshot = {
            let mut ctx = lock(&self.shared.context);
            ctx.occupancy = ContextOccupancy::UnknownAfterCompaction;
            *ctx
        };
        self.shared.emit(Event::Context(snapshot));
        Ok(Some(Running {
            events: receiver,
            control: Arc::new(AcpControl {
                connection: Arc::clone(&self.agent.connection),
                shared: Arc::clone(&self.shared),
            }),
        }))
    }

    fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
        Some(Arc::clone(&self.shared) as Arc<dyn LiveContext>)
    }

    fn close(&mut self) {
        self.leave(false);
    }
}

impl AcpSession {
    /// Ends the session in the run that serves it. `wait` is for a session
    /// about to be continued in another run, which should find it closed.
    fn leave(&mut self, wait: bool) {
        lock(&self.agent.hub.sessions).remove(&self.shared.session);
        let connection = &self.agent.connection;
        if connection.alive() {
            if lock(&self.shared.fold).open > 0 {
                let _ =
                    connection.notify("session/cancel", json!({"sessionId": self.shared.session}));
                self.shared.abandon_requests(connection);
            }
            if self.agent.capabilities.close {
                let connection = Arc::clone(connection);
                let session = self.shared.session.clone();
                let close = move || {
                    let _ = connection.call(
                        "session/close",
                        json!({"sessionId": session}),
                        Duration::from_secs(10),
                    );
                };
                if wait {
                    close();
                } else {
                    // Nothing depends on the answer.
                    thread::spawn(close);
                }
            }
        }
        self.shared
            .emit(Event::Finished(Finish::failed(Failure::other(
                "The session was closed.",
            ))));
    }
}

struct AcpControl {
    connection: Arc<Connection>,
    shared: Arc<Shared>,
}

impl Control for AcpControl {
    fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure> {
        // Already answered: the turn was stopped meanwhile.
        let Some(request) = lock(&self.shared.fold).pending.remove(&ask.id) else {
            return Ok(());
        };
        match reply {
            Reply::Choice { id, .. } => self.connection.respond(
                &request,
                json!({"outcome": {"outcome": "selected", "optionId": id}}),
            ),
            // A request that offers no way to say no is left by stopping
            // the turn, which is what the protocol's `cancelled` means.
            _ => {
                self.connection
                    .respond(&request, json!({"outcome": {"outcome": "cancelled"}}))?;
                self.interrupt()
            }
        }
    }

    fn interrupt(&self) -> Result<(), Failure> {
        lock(&self.shared.fold).interrupted = true;
        let open = self.shared.withdraw_requests();
        let sent = self
            .connection
            .notify("session/cancel", json!({"sessionId": self.shared.session}));
        // The protocol's order: the turn is cancelled, then each request it
        // left open is answered `cancelled`.
        for request in open {
            let _ = self
                .connection
                .respond(&request, json!({"outcome": {"outcome": "cancelled"}}));
        }
        sent
    }

    fn steer(&self, message: &str) -> Result<(), Failure> {
        if !self.shared.profile.steers {
            return Err(Failure::other(format!(
                "{} takes a new message when its turn is over.",
                self.shared.profile.name
            )));
        }
        prompt(&self.connection, &self.shared, message, &[], true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents_rpc::test_support::{FakeAgent, Respond, Send, agent};
    use std::sync::mpsc::Receiver;

    fn options() -> Value {
        json!([
            {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "default",
             "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]},
            {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "gemini-flash",
             "options": [{"group": "g", "name": "Gemini", "options": [
                 {"value": "gemini-flash", "name": "Gemini Flash"},
                 {"value": "gemini-pro", "name": "Gemini Pro"}]}]},
            {"id": "thinking", "name": "Thinking level", "category": "thought_level", "type": "select", "currentValue": "medium",
             "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"},
                         {"value": "high", "name": "High"}, {"value": "extra", "name": "Extra"}, {"value": "max", "name": "Max"}]},
        ])
    }

    /// An agent that greets with `capabilities`, opens sessions, takes
    /// settings, and plays `turn` for each prompt.
    fn playing(
        capabilities: Value,
        turn: impl Fn(&Value, &Send) + std::marker::Send + Sync + 'static,
    ) -> Respond {
        Arc::new(move |frame, send| {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            match frame.get("method").and_then(Value::as_str) {
                Some("initialize") => send(json!({"id": id, "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": capabilities,
                    "agentInfo": {"name": "agent", "version": "0"},
                    "authMethods": [],
                }})),
                Some("session/new") => {
                    send(
                        json!({"id": id, "result": {"sessionId": "s1", "configOptions": options()}}),
                    );
                }
                Some("session/resume" | "session/load") => {
                    if frame["method"] == "session/load" {
                        send(
                            json!({"method": "session/update", "params": {"sessionId": "old", "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "something said long ago"}}}}),
                        );
                    }
                    send(json!({"id": id, "result": {"configOptions": options()}}));
                }
                Some("session/set_config_option" | "session/set_mode" | "session/close") => {
                    send(json!({"id": id, "result": {}}));
                }
                Some("session/prompt") => turn(frame, send),
                _ => {}
            }
        })
    }

    fn update(send: &Send, update: Value) {
        send(json!({"method": "session/update", "params": {"sessionId": "s1", "update": update}}));
    }

    fn said(send: &Send, message: &str, words: &str) {
        update(
            send,
            json!({"sessionUpdate": "agent_message_chunk", "messageId": message,
                   "content": {"type": "text", "text": words}}),
        );
    }

    fn ended(send: &Send, frame: &Value, reason: &str) {
        send(json!({"id": frame["id"], "result": {"stopReason": reason}}));
    }

    fn driver(fake: &FakeAgent) -> AcpDriver {
        AcpDriver::with_launcher(ANTIGRAVITY, Arc::clone(&fake.launcher))
    }

    fn driver_for_antigravity(fake: &FakeAgent) -> AcpDriver {
        driver(fake)
    }

    fn spec(role: Role) -> Spec {
        Spec {
            cwd: std::env::temp_dir(),
            model: agents::DEFAULT_MODEL.to_owned(),
            role,
            permissions: match role {
                Role::Consult => Permissions::ReadOnly,
                Role::Coding => Permissions::Ask,
            },
            resume: None,
            instructions: String::new(),
            mcp_servers: Vec::new(),
        }
    }

    fn collect(events: &Receiver<Event>) -> Vec<Event> {
        let mut collected = Vec::new();
        loop {
            let event = events
                .recv_timeout(Duration::from_secs(5))
                .expect("the turn ends");
            let last = matches!(event, Event::Finished(_));
            collected.push(event);
            if last {
                return collected;
            }
        }
    }

    fn next(events: &Receiver<Event>, wanted: impl Fn(&Event) -> bool) -> Event {
        loop {
            let event = events
                .recv_timeout(Duration::from_secs(5))
                .expect("an event");
            if wanted(&event) {
                return event;
            }
        }
    }

    #[test]
    fn a_turn_is_text_thought_and_tool_calls_until_the_prompt_is_answered() {
        let fake = agent(
            true,
            playing(json!({}), |frame, send| {
                update(
                    send,
                    json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Tests first."}}),
                );
                said(send, "m1", "Running ");
                said(send, "m1", "the tests.");
                update(
                    send,
                    json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "cargo test",
                           "kind": "execute", "status": "pending", "rawInput": {"command": "cargo test"}}),
                );
                update(
                    send,
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress",
                           "content": [{"type": "content", "content": {"type": "text", "text": "running 3 tests"}}]}),
                );
                update(
                    send,
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                           "content": [{"type": "content", "content": {"type": "text", "text": "running 3 tests\nok"}}]}),
                );
                said(send, "m2", "All pass.");
                update(
                    send,
                    json!({"sessionUpdate": "usage_update", "used": 5300, "size": 200_000}),
                );
                ended(send, frame, "end_turn");
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        assert_eq!(session.id(), "s1");
        let running = session.send("run the tests", "").expect("a turn");
        let events = collect(&running.events);

        let greeting = &fake.frames("initialize")[0]["params"];
        assert_eq!(greeting["protocolVersion"], 1);
        assert_eq!(greeting["clientInfo"]["name"], "goshcoder");
        // Nothing of the client's is offered: the agent uses its own tools.
        assert_eq!(greeting["clientCapabilities"]["terminal"], false);
        assert_eq!(greeting["clientCapabilities"]["fs"]["writeTextFile"], false);
        let opened = &fake.frames("session/new")[0]["params"];
        assert!(std::path::Path::new(opened["cwd"].as_str().expect("a path")).is_absolute());
        assert_eq!(opened["mcpServers"], json!([]));
        assert_eq!(
            fake.frames("session/prompt")[0]["params"]["prompt"],
            json!([{"type": "text", "text": "run the tests"}])
        );

        let start = events
            .iter()
            .find_map(|event| match event {
                Event::ToolStarted(start) => Some(start.clone()),
                _ => None,
            })
            .expect("a tool call");
        assert_eq!(
            start.activity,
            Activity::Shell {
                command: "cargo test".to_owned()
            }
        );
        assert_eq!(start.name, "execute");
        let texts = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(texts, "Running the tests.\n\nAll pass.");
        assert!(events.contains(&Event::Thinking("Tests first.".to_owned())));
        // How large the context is, as the agent says with its usage.
        assert!(events.contains(&Event::Window(200_000)), "{events:?}");
        // Output streams as the content grows, then the whole is the result.
        assert!(events.contains(&Event::ToolOutput {
            id: "t1".to_owned(),
            delta: "running 3 tests".to_owned()
        }));
        assert!(events.contains(&Event::ToolOutput {
            id: "t1".to_owned(),
            delta: "\nok".to_owned()
        }));
        assert!(events.contains(&Event::ToolFinished(ToolEnd {
            id: "t1".to_owned(),
            output: "running 3 tests\nok".to_owned(),
            is_error: false,
            diff: String::new(),
            background: false,
        })));
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        assert_eq!(finish.usage.input, 5300);
    }

    #[test]
    fn a_request_for_permission_is_put_to_the_user_and_their_choice_sent_back() {
        let prompt = Arc::new(Mutex::new(Value::Null));
        let asked = Arc::clone(&prompt);
        let fake = agent(
            true,
            Arc::new(move |frame, send| {
                let asked = Arc::clone(&asked);
                playing(json!({}), move |frame, send| {
                    *lock(&asked) = frame["id"].clone();
                    update(
                        send,
                        json!({"sessionUpdate": "tool_call", "toolCallId": "e1", "title": "Edit notes.txt",
                               "kind": "edit", "status": "pending",
                               "locations": [{"path": "/work/notes.txt"}],
                               "content": [{"type": "diff", "path": "/work/notes.txt",
                                            "oldText": "one\ntwo\n", "newText": "one\nthree\n"}]}),
                    );
                    send(
                        json!({"id": 77, "method": "session/request_permission", "params": {
                        "sessionId": "s1", "toolCall": {"toolCallId": "e1"},
                        "options": [
                            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                            {"optionId": "no", "name": "Deny", "kind": "reject_once"}]}}),
                    );
                })(frame, send);
                // The choice arrives: the edit is made and the turn ends.
                if frame.get("method").is_none() && frame["id"] == 77 {
                    update(
                        send,
                        json!({"sessionUpdate": "tool_call_update", "toolCallId": "e1", "status": "completed"}),
                    );
                    send(json!({"id": *lock(&prompt), "result": {"stopReason": "end_turn"}}));
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("change the notes", "").expect("a turn");
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Change this file?");
        assert!(ask.detail.starts_with("/work/notes.txt"), "{}", ask.detail);
        assert!(ask.detail.contains("-two") && ask.detail.contains("+three"));
        assert_eq!(ask.tool.as_deref(), Some("e1"));
        let AskKind::Approval(choices) = &ask.kind else {
            panic!("not an approval");
        };
        assert_eq!(
            choices
                .iter()
                .map(|choice| (choice.id.as_str(), choice.allows))
                .collect::<Vec<_>>(),
            [("yes", true), ("always", true), ("no", false)]
        );
        running
            .control
            .reply(
                &ask,
                &Reply::Choice {
                    id: "yes".to_owned(),
                    feedback: String::new(),
                },
            )
            .expect("answered");
        let events = collect(&running.events);
        assert_eq!(
            fake.await_answers(1)[0],
            json!({"jsonrpc": "2.0", "id": 77,
                   "result": {"outcome": {"outcome": "selected", "optionId": "yes"}}})
        );
        let end = events
            .iter()
            .find_map(|event| match event {
                Event::ToolFinished(end) => Some(end.clone()),
                _ => None,
            })
            .expect("the edit ends");
        assert_eq!(end.output, "Changed /work/notes.txt.");
        assert!(end.diff.contains("-two\n+three"), "{}", end.diff);
    }

    #[test]
    fn stopping_a_turn_cancels_it_and_every_request_it_left_open() {
        let prompt = Arc::new(Mutex::new(Value::Null));
        let asked = Arc::clone(&prompt);
        let fake = agent(
            true,
            Arc::new(move |frame, send| {
                let asked = Arc::clone(&asked);
                playing(json!({}), move |frame, send| {
                    *lock(&asked) = frame["id"].clone();
                    send(
                        json!({"id": 9, "method": "session/request_permission", "params": {
                        "sessionId": "s1",
                        "toolCall": {"toolCallId": "c1", "title": "rm -rf build", "kind": "execute"},
                        "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}]}}),
                    );
                })(frame, send);
                if frame.get("method").and_then(Value::as_str) == Some("session/cancel") {
                    send(json!({"id": *lock(&prompt), "result": {"stopReason": "cancelled"}}));
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("clean up", "").expect("a turn");
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Run this command?");
        assert_eq!(ask.detail, "rm -rf build");
        running.control.interrupt().expect("interrupted");
        let events = collect(&running.events);
        assert!(events.contains(&Event::Settled { id: ask.id.clone() }));
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Cancelled);
        assert_eq!(
            fake.await_answers(1)[0]["result"],
            json!({"outcome": {"outcome": "cancelled"}})
        );
        // An answer that comes after all is not sent twice.
        running
            .control
            .reply(&ask, &Reply::Dismissed)
            .expect("nothing to do");
        assert_eq!(fake.answers().len(), 1);
    }

    #[test]
    fn a_consultation_plans_and_the_model_is_one_the_agent_offers() {
        let fake = agent(
            true,
            playing(
                json!({"sessionCapabilities": {"systemPrompt": {}}}),
                |frame, send| ended(send, frame, "end_turn"),
            ),
        );
        let driver = driver(&fake);
        let mut consult = spec(Role::Consult);
        consult.model = "Gemini Pro".to_owned();
        consult.instructions = "You review plans.".to_owned();
        let mut session = driver.open(&consult).expect("a session");
        let settings = fake
            .frames("session/set_config_option")
            .iter()
            .map(|frame| {
                (
                    frame["params"]["configId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    frame["params"]["value"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            settings,
            [
                ("model".to_owned(), "gemini-pro".to_owned()),
                ("mode".to_owned(), "plan".to_owned())
            ]
        );
        // The agent takes standing instructions, so they are not repeated
        // in the message.
        let prompt = &fake.frames("session/new")[0]["params"]["systemPrompt"];
        assert_eq!(prompt["mode"], "append");
        let standing = prompt["content"][0]["text"].as_str().expect("text");
        assert!(standing.starts_with("You review plans."));
        assert!(standing.contains("only read and answer"));
        let running = session
            .send("is this plan sound?", "xhigh")
            .expect("a turn");
        collect(&running.events);
        assert_eq!(
            fake.frames("session/prompt")[0]["params"]["prompt"][0]["text"],
            "is this plan sound?"
        );
        // GoshCoder's level, under the agent's name for it.
        let level = fake
            .frames("session/set_config_option")
            .pop()
            .expect("a setting");
        assert_eq!(level["params"]["configId"], "thinking");
        assert_eq!(level["params"]["value"], "extra");

        let mut unknown = spec(Role::Coding);
        unknown.model = "gemini-ultra".to_owned();
        let failure = driver.open(&unknown).err().expect("no such model");
        assert_eq!(
            failure.message,
            "Antigravity does not offer a model called gemini-ultra. It offers: gemini-flash, gemini-pro."
        );
    }

    #[test]
    fn full_permissions_answer_the_agents_requests_and_planning_is_its_planning_mode() {
        let prompt = Arc::new(Mutex::new(Value::Null));
        let asked = Arc::clone(&prompt);
        let fake = agent(
            true,
            Arc::new(move |frame, send| {
                let asked = Arc::clone(&asked);
                playing(json!({}), move |frame, send| {
                    *lock(&asked) = frame["id"].clone();
                    send(
                        json!({"id": 31, "method": "session/request_permission", "params": {
                        "sessionId": "s1",
                        "toolCall": {"toolCallId": "c1", "title": "cargo build", "kind": "execute"},
                        "options": [
                            {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                            {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "no", "name": "Deny", "kind": "reject_once"}]}}),
                    );
                })(frame, send);
                if frame.get("method").is_none() && frame["id"] == 31 {
                    send(json!({"id": *lock(&prompt), "result": {"stopReason": "end_turn"}}));
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a session");
        // The mode the agent began in is left alone.
        assert!(fake.frames("session/set_config_option").is_empty());
        let events = collect(&session.send("build", "").expect("a turn").events);
        // Nobody was asked: the narrowest yes was given.
        assert!(!events.iter().any(|event| matches!(event, Event::Asked(_))));
        assert_eq!(
            fake.await_answers(1)[0]["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "once"}})
        );

        // Planning: the agent's planning mode. Asking again: the mode it
        // began in.
        let setting = |index: usize| {
            let frame = &fake.frames("session/set_config_option")[index]["params"];
            (
                frame["configId"].as_str().unwrap_or_default().to_owned(),
                frame["value"].as_str().unwrap_or_default().to_owned(),
            )
        };
        assert!(
            session
                .set_permissions(Permissions::ReadOnly)
                .expect("an answer")
        );
        assert_eq!(setting(0), ("mode".to_owned(), "plan".to_owned()));
        assert!(
            session
                .set_permissions(Permissions::Ask)
                .expect("an answer")
        );
        assert_eq!(setting(1), ("mode".to_owned(), "default".to_owned()));
        // And now the request is the user's to answer.
        let running = session.send("build", "").expect("a turn");
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Run this command?");
        running.control.interrupt().expect("stopped");
    }

    /// The user's MCP servers, of every kind there is.
    fn users_servers() -> Vec<agents::McpServer> {
        use crate::mcp_config::Transport;
        let server = |name: &str, transport| agents::McpServer {
            name: name.to_owned(),
            transport,
            start_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_secs(120),
        };
        let pairs = |name: &str, value: &str| BTreeMap::from([(name.to_owned(), value.to_owned())]);
        vec![
            server(
                "files",
                Transport::Stdio {
                    command: "/opt/tools/files-server".to_owned(),
                    args: vec!["--root".to_owned(), ".".to_owned()],
                    env: pairs("API_KEY", "s3cret"),
                    cwd: None,
                },
            ),
            server(
                "rooted",
                Transport::Stdio {
                    command: "/opt/tools/rooted".to_owned(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    cwd: Some(PathBuf::from("/srv/data")),
                },
            ),
            server(
                "search",
                Transport::Http {
                    url: "https://mcp.example.com/mcp".to_owned(),
                    headers: pairs("Authorization", "Bearer s3cret"),
                },
            ),
            server(
                "events",
                Transport::Sse {
                    url: "https://mcp.example.com/sse".to_owned(),
                    headers: BTreeMap::new(),
                },
            ),
        ]
    }

    /// The user's MCP servers go with a session in the protocol's own
    /// shape: a program always, a server reached over HTTP or SSE only to
    /// an agent that says it takes those, and what cannot go is named.
    #[test]
    fn the_users_mcp_servers_go_with_a_session_in_the_protocols_shape() {
        // The program's path is sent as it resolves from the workspace:
        // on Windows a path with no drive is one on the workspace's drive.
        let named = Path::new("/opt/tools/files-server");
        let program = std::path::absolute(std::env::temp_dir())
            .expect("a path")
            .join(named)
            .to_string_lossy()
            .into_owned();
        let files = json!({"name": "files", "command": program,
            "args": ["--root", "."], "env": [{"name": "API_KEY", "value": "s3cret"}]});
        let search = json!({"type": "http", "name": "search", "url": "https://mcp.example.com/mcp",
            "headers": [{"name": "Authorization", "value": "Bearer s3cret"}]});
        let events = json!({"type": "sse", "name": "events",
            "url": "https://mcp.example.com/sse", "headers": []});
        let quiet = |frame: &Value, send: &Send| ended(send, frame, "end_turn");

        // An agent that says it takes servers over HTTP, and not over SSE.
        let fake = agent(
            true,
            playing(
                json!({"loadSession": true, "mcpCapabilities": {"http": true, "sse": false}}),
                quiet,
            ),
        );
        let driver = driver(&fake);
        assert!(Driver::takes_mcp_servers(&driver));
        let mut session = driver
            .open(&Spec {
                mcp_servers: users_servers(),
                ..spec(Role::Coding)
            })
            .expect("a session");
        assert_eq!(
            fake.frames("session/new")[0]["params"]["mcpServers"],
            json!([files, search])
        );
        assert_eq!(
            session.mcp_left_out(),
            [
                "rooted (it is set to run in a directory of its own, which this agent cannot be told)",
                "events (it takes no servers reached over SSE)"
            ]
        );

        // A plan is made read-only: the session is continued without its
        // servers, and with them again when the plan is carried out.
        assert!(
            session
                .set_permissions_with(Permissions::ReadOnly, &[])
                .expect("moved")
        );
        let loaded = fake.frames("session/load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0]["params"]["sessionId"], "s1");
        assert_eq!(loaded[0]["params"]["mcpServers"], json!([]));
        assert!(session.mcp_left_out().is_empty());
        assert!(
            session
                .set_permissions_with(Permissions::Ask, &users_servers())
                .expect("moved")
        );
        assert_eq!(
            fake.frames("session/load")[1]["params"]["mcpServers"],
            json!([files, search])
        );
        // The same servers again: the session stays as it is.
        assert!(
            session
                .set_permissions_with(Permissions::Ask, &users_servers())
                .expect("unchanged")
        );
        assert!(
            session
                .set_permissions(Permissions::Ask)
                .expect("unchanged")
        );
        assert_eq!(fake.frames("session/load").len(), 2);
        assert_eq!(fake.frames("session/new").len(), 1);

        // An agent that says nothing of what it takes is given programs
        // only; one that takes SSE too is given all three.
        let plain = agent(true, playing(json!({}), quiet));
        let session = AcpDriver::with_launcher(ANTIGRAVITY, Arc::clone(&plain.launcher))
            .open(&Spec {
                mcp_servers: users_servers(),
                ..spec(Role::Coding)
            })
            .expect("a session");
        assert_eq!(
            plain.frames("session/new")[0]["params"]["mcpServers"],
            json!([files])
        );
        assert_eq!(session.mcp_left_out().len(), 3);
        assert!(
            session.mcp_left_out()[1].starts_with("search (it takes no servers reached over HTTP)")
        );
        let every = agent(
            true,
            playing(
                json!({"mcpCapabilities": {"http": true, "sse": true}}),
                quiet,
            ),
        );
        AcpDriver::with_launcher(ANTIGRAVITY, Arc::clone(&every.launcher))
            .open(&Spec {
                mcp_servers: users_servers(),
                ..spec(Role::Coding)
            })
            .expect("a session");
        assert_eq!(
            every.frames("session/new")[0]["params"]["mcpServers"],
            json!([files, search, events])
        );
    }

    /// A program named without its directory is sent as the path it is
    /// found at, which is what the protocol asks for.
    #[cfg(unix)]
    #[test]
    fn a_servers_command_is_sent_as_the_path_it_is_found_at() {
        let named = agents::McpServer {
            transport: crate::mcp_config::Transport::Stdio {
                command: "sh".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
            },
            ..users_servers().remove(0)
        };
        let (given, left_out) = mcp_servers(&[named], Capabilities::default(), Path::new("/"));
        assert!(left_out.is_empty());
        let command = Path::new(given[0]["command"].as_str().expect("a command"));
        assert!(
            command.is_absolute() && command.ends_with("sh"),
            "{command:?}"
        );
    }

    /// Antigravity approves its own steps when it is started to, for every
    /// session of that run. Work the user chose to run with full
    /// permissions gets that run; a session that asks, plans or is only
    /// consulted never shares it.
    #[test]
    fn work_with_full_permissions_is_served_by_the_run_that_approves_its_own_steps() {
        let capable = || json!({"sessionCapabilities": {"resume": {}, "close": {}}});
        let asking = agent(
            true,
            playing(capable(), |frame, send| ended(send, frame, "end_turn")),
        );
        let approving = agent(
            true,
            playing(capable(), |frame, send| ended(send, frame, "end_turn")),
        );
        let driver = AcpDriver::with_launchers(
            ANTIGRAVITY,
            Arc::clone(&asking.launcher),
            Some(Arc::clone(&approving.launcher)),
        );

        // Work that asks: the ordinary run. The other is not even started.
        let mut work = driver.open(&spec(Role::Coding)).expect("a session");
        assert_eq!(asking.frames("session/new").len(), 1);
        assert!(approving.frames("initialize").is_empty());

        // Full permissions, chosen mid-conversation: the session is closed
        // where it was and continued in the run that approves.
        assert!(work.set_permissions(Permissions::Full).expect("moved"));
        assert_eq!(
            asking.frames("session/close")[0]["params"]["sessionId"],
            "s1"
        );
        assert_eq!(
            approving.frames("session/resume")[0]["params"]["sessionId"],
            "s1"
        );
        collect(&work.send("build", "").expect("a turn").events);
        assert_eq!(approving.frames("session/prompt").len(), 1);
        assert!(asking.frames("session/prompt").is_empty());

        // A plan to be made: back in the ordinary run, in its planning mode.
        assert!(work.set_permissions(Permissions::ReadOnly).expect("moved"));
        assert_eq!(
            approving.frames("session/close")[0]["params"]["sessionId"],
            "s1"
        );
        assert_eq!(
            asking.frames("session/resume")[0]["params"]["sessionId"],
            "s1"
        );
        let planning = &asking.frames("session/set_config_option")[0]["params"];
        assert_eq!(
            (&planning["configId"], &planning["value"]),
            (&json!("mode"), &json!("plan"))
        );
        collect(&work.send("plan", "").expect("a turn").events);
        assert_eq!(asking.frames("session/prompt").len(), 1);
        work.close();

        // A consultation is never served by the run that approves, whatever
        // it is opened with.
        let mut consult = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Consult)
            })
            .expect("a session");
        assert_eq!(asking.frames("session/new").len(), 2);
        assert!(approving.frames("session/new").is_empty());
        consult.close();

        // Work that is to have full permissions from the start opens there.
        let _full = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a session");
        assert_eq!(approving.frames("session/new").len(), 1);
        assert_eq!(asking.frames("session/new").len(), 2);
    }

    /// Kiro takes full permissions as a policy preset asked for with the
    /// session, when it says it knows its own extensions. Changing the level
    /// reopens the session with or without it. An older Kiro, which knows
    /// none, has its requests answered yes here instead.
    #[test]
    fn a_preset_asked_for_with_the_session_is_kiros_full_permissions() {
        let current = || {
            json!({"loadSession": true,
                   "_meta": {"kiro": {"extensionMethods": ["_kiro/session/compact"]}}})
        };
        let fake = agent(
            true,
            playing(current(), |frame, send| ended(send, frame, "end_turn")),
        );
        let driver = AcpDriver::with_launcher(KIRO, Arc::clone(&fake.launcher));
        let mut work = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a session");
        let preset = json!({"kiro": {"policyPreset": ["allow-all"]}});
        assert_eq!(fake.frames("session/new")[0]["params"]["_meta"], preset);

        // Asking again: the session is loaded without the preset.
        assert!(work.set_permissions(Permissions::Ask).expect("reopened"));
        let loaded = fake.frames("session/load");
        assert_eq!(loaded[0]["params"]["sessionId"], "s1");
        assert!(loaded[0]["params"].get("_meta").is_none(), "{loaded:?}");
        // And full again: loaded with it.
        assert!(work.set_permissions(Permissions::Full).expect("reopened"));
        assert_eq!(fake.frames("session/load")[1]["params"]["_meta"], preset);
        // A consultation never asks for it, whatever it is opened with.
        work.close();
        let _consult = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Consult)
            })
            .expect("a session");
        assert!(
            fake.frames("session/new")[1]["params"]
                .get("_meta")
                .is_none()
        );

        // The older server: no preset is sent, and what it asks is answered.
        let prompt = Arc::new(Mutex::new(Value::Null));
        let asked = Arc::clone(&prompt);
        let older = agent(
            true,
            Arc::new(move |frame, send| {
                let asked = Arc::clone(&asked);
                playing(json!({"loadSession": true}), move |frame, send| {
                    *lock(&asked) = frame["id"].clone();
                    send(
                        json!({"id": 41, "method": "session/request_permission", "params": {
                        "sessionId": "s1",
                        "toolCall": {"toolCallId": "c1", "title": "cargo build", "kind": "execute"},
                        "options": [
                            {"optionId": "accept", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Deny", "kind": "reject_once"}]}}),
                    );
                })(frame, send);
                if frame.get("method").is_none() && frame["id"] == 41 {
                    send(json!({"id": *lock(&prompt), "result": {"stopReason": "end_turn"}}));
                }
            }),
        );
        let mut session = AcpDriver::with_launcher(KIRO, Arc::clone(&older.launcher))
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a session");
        assert!(
            older.frames("session/new")[0]["params"]
                .get("_meta")
                .is_none()
        );
        let events = collect(&session.send("build", "").expect("a turn").events);
        assert!(!events.iter().any(|event| matches!(event, Event::Asked(_))));
        assert_eq!(
            older.await_answers(1)[0]["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "accept"}})
        );
    }

    /// Copilot CLI can be started unable to write or to run anything: that
    /// run serves consultations and planning, and holds them to reading by
    /// the agent's own doing. An agent with no such start and no planning
    /// mode is not held by anything of its own, and says so.
    #[test]
    fn a_run_that_cannot_change_anything_serves_what_may_only_read() {
        let plain = || json!({"sessionCapabilities": {"close": {}}, "loadSession": true});
        let asking = agent(
            true,
            playing(plain(), |frame, send| ended(send, frame, "end_turn")),
        );
        let reading = agent(
            true,
            playing(plain(), |frame, send| ended(send, frame, "end_turn")),
        );
        let driver = AcpDriver::with_runs(
            COPILOT,
            Arc::clone(&asking.launcher),
            None,
            Some(Arc::clone(&reading.launcher)),
        );
        let consult = driver.open(&spec(Role::Consult)).expect("a session");
        assert!(consult.holds_to_reading());
        assert_eq!(reading.frames("session/new").len(), 1);
        assert!(asking.frames("initialize").is_empty());
        drop(consult);

        // Work that asks is the ordinary run; a plan to be made moves it.
        let mut work = driver.open(&spec(Role::Coding)).expect("a session");
        assert_eq!(asking.frames("session/new").len(), 1);
        assert!(work.set_permissions(Permissions::ReadOnly).expect("moved"));
        assert!(work.holds_to_reading());
        assert_eq!(
            reading.frames("session/load")[0]["params"]["sessionId"],
            "s1"
        );
        assert!(work.set_permissions(Permissions::Ask).expect("moved"));
        assert_eq!(
            asking.frames("session/load")[0]["params"]["sessionId"],
            "s1"
        );
        assert_eq!(
            COPILOT.reading,
            ["--acp", "--deny-tool=shell", "--deny-tool=write"]
        );

        // Kiro lists no planning mode here and has no such start.
        let modeless = agent(
            true,
            Arc::new(|frame, send| {
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                match frame.get("method").and_then(Value::as_str) {
                    Some("initialize") => send(json!({"id": id, "result": {
                        "protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}})),
                    Some("session/new") => send(json!({"id": id, "result": {
                        "sessionId": "s1",
                        "configOptions": [{"id": "mode", "category": "mode", "type": "select",
                            "currentValue": "default",
                            "options": [{"value": "default", "name": "Default"},
                                        {"value": "spec", "name": "Spec"}]}]}})),
                    _ => {}
                }
            }),
        );
        let session = AcpDriver::with_launcher(KIRO, Arc::clone(&modeless.launcher))
            .open(&spec(Role::Consult))
            .expect("a session");
        assert!(!session.holds_to_reading());
        // One that lists a planning mode is put in it, and is held by that.
        let planner = agent(
            true,
            playing(json!({}), |frame, send| ended(send, frame, "end_turn")),
        );
        let session = AcpDriver::with_launcher(KIRO, Arc::clone(&planner.launcher))
            .open(&spec(Role::Consult))
            .expect("a session");
        assert!(session.holds_to_reading());
    }

    /// An agent that takes commands as messages compacts with its own
    /// command, once it has listed it, and with what to keep after it.
    #[test]
    fn an_agent_that_lists_a_compact_command_compacts_when_sent_it() {
        let fake = agent(
            true,
            Arc::new(|frame, send| {
                playing(json!({}), |frame, send| ended(send, frame, "end_turn"))(frame, send);
                if frame.get("method").and_then(Value::as_str) == Some("session/new") {
                    update(
                        send,
                        json!({"sessionUpdate": "available_commands_update", "availableCommands": [
                            {"name": "compact", "description": "Summarize the conversation"}]}),
                    );
                }
            }),
        );
        let driver = AcpDriver::with_launcher(COPILOT, Arc::clone(&fake.launcher));
        assert!(driver.compaction_takes_instructions());
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        // The list arrives after the session opens; a turn is long enough.
        collect(&session.send("hello", "").expect("a turn").events);
        let running = session
            .compact("keep the\ntest names")
            .expect("asked")
            .expect("it can");
        collect(&running.events);
        assert_eq!(
            fake.frames("session/prompt")[1]["params"]["prompt"],
            json!([{"type": "text", "text": "/compact keep the test names"}])
        );

        // One that lists no such command, or has none, cannot be asked.
        let silent = agent(
            true,
            playing(json!({}), |frame, send| ended(send, frame, "end_turn")),
        );
        let mut session = AcpDriver::with_launcher(COPILOT, Arc::clone(&silent.launcher))
            .open(&spec(Role::Coding))
            .expect("a session");
        assert!(session.compact("").expect("asked").is_none());
        let mut session = driver_for_antigravity(&fake)
            .open(&spec(Role::Coding))
            .expect("a session");
        assert!(session.compact("").expect("asked").is_none());
    }

    /// The real program is started with the flag Antigravity documents for
    /// this, and without it for everything else.
    #[test]
    fn antigravity_is_started_with_its_own_flag_for_full_permissions() {
        assert_eq!(
            ANTIGRAVITY.full,
            Full::Launch(&["acp", "--dangerously-skip-permissions"])
        );
        assert_eq!(ANTIGRAVITY.arguments, ["acp"]);
        // Grok Build's switch goes between the words of its command, which
        // is why a run's arguments are given whole.
        assert_eq!(GROK.arguments, ["agent", "stdio"]);
        assert_eq!(
            GROK.full,
            Full::Launch(&["agent", "--always-approve", "stdio"])
        );
        // OpenCode's planning mode leaves its shell alone: it is not said
        // to be held by it.
        let held_by_mode = |provider: &str| {
            PROFILES
                .iter()
                .find(|profile| profile.provider == provider)
                .is_some_and(|profile| profile.reading_holds || profile.asks_before_changing)
        };
        assert!(!held_by_mode(OPENCODE_PROVIDER_ID));
        assert!(held_by_mode(KIMI_PROVIDER_ID));
        // An agent whose full permissions are a mode has no second run,
        // and none of them is started with a switch for it.
        for profile in [KIMI, VIBE, DEVIN] {
            assert!(matches!(profile.full, Full::Mode(_)), "{}", profile.name);
        }
        // Every agent is its own provider, prefix and program.
        for (index, profile) in PROFILES.iter().enumerate() {
            for other in &PROFILES[index + 1..] {
                assert_ne!(profile.provider, other.provider);
                assert_ne!(profile.prefix, other.prefix);
                assert_ne!(profile.binary_environment, other.binary_environment);
            }
        }
        // GitHub Copilot CLI's, and how it is started at all.
        assert_eq!(COPILOT.arguments, ["--acp"]);
        assert_eq!(COPILOT.full, Full::Launch(&["--acp", "--allow-all"]));
        // Kiro takes them with the session, not when it is started.
        assert_eq!(KIRO.arguments, ["acp"]);
        assert_eq!(
            KIRO.full,
            Full::Preset {
                vendor: "kiro",
                key: "policyPreset",
                value: "allow-all"
            }
        );
    }

    /// A prompt's content is blocks: the words, then each picture as the
    /// protocol's `image` block. Only an agent that says its prompts take
    /// pictures is sent any.
    #[test]
    fn pictures_go_as_image_blocks_to_an_agent_that_says_it_takes_them() {
        let picture = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let sees = agent(
            true,
            playing(
                json!({"promptCapabilities": {"image": true}}),
                |frame, send| {
                    ended(send, frame, "end_turn");
                },
            ),
        );
        let mut session = driver(&sees).open(&spec(Role::Coding)).expect("a session");
        assert!(session.takes_images());
        collect(
            &session
                .send_with("what is this?", &[picture], "")
                .expect("a turn")
                .events,
        );
        assert_eq!(
            sees.frames("session/prompt")[0]["params"]["prompt"],
            json!([
                {"type": "text", "text": "what is this?"},
                {"type": "image", "mimeType": "image/png", "data": "AAAA"}
            ])
        );

        let blind = agent(
            true,
            playing(json!({}), |frame, send| ended(send, frame, "end_turn")),
        );
        let session = driver(&blind).open(&spec(Role::Coding)).expect("a session");
        assert!(!session.takes_images());
    }

    #[test]
    fn instructions_an_agent_has_no_place_for_go_with_the_first_message() {
        let fake = agent(
            true,
            playing(json!({}), |frame, send| ended(send, frame, "end_turn")),
        );
        let driver = driver(&fake);
        let mut consult = spec(Role::Consult);
        consult.instructions = "You review plans.".to_owned();
        let mut session = driver.open(&consult).expect("a session");
        assert!(
            fake.frames("session/new")[0]["params"]
                .get("systemPrompt")
                .is_none()
        );
        collect(&session.send("first", "").expect("a turn").events);
        collect(&session.send("second", "").expect("a turn").events);
        let prompts = fake.frames("session/prompt");
        let first = prompts[0]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("text");
        assert!(first.starts_with("You review plans."), "{first}");
        assert!(first.contains("only read and answer") && first.ends_with("first"));
        assert_eq!(prompts[1]["params"]["prompt"][0]["text"], "second");
    }

    #[test]
    fn an_earlier_session_is_resumed_or_loaded_as_the_agent_can() {
        let resumes = agent(
            true,
            playing(
                json!({"sessionCapabilities": {"resume": {}, "close": {}}}),
                |frame, send| ended(send, frame, "end_turn"),
            ),
        );
        let mut earlier = spec(Role::Coding);
        earlier.resume = Some("old".to_owned());
        let mut session = driver(&resumes).open(&earlier).expect("resumed");
        assert_eq!(session.id(), "old");
        assert_eq!(
            resumes.frames("session/resume")[0]["params"]["sessionId"],
            "old"
        );
        session.close();
        assert_eq!(
            resumes.await_frame("session/close")["params"]["sessionId"],
            "old"
        );

        let loads = agent(
            true,
            playing(json!({"loadSession": true}), |frame, send| {
                said(send, "m", "now");
                ended(send, frame, "end_turn");
            }),
        );
        let mut session = driver(&loads).open(&earlier).expect("loaded");
        assert_eq!(loads.frames("session/load").len(), 1);
        // What was replayed while loading is not part of the next turn.
        let events = collect(&session.send("go on", "").expect("a turn").events);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Text(text) if text.contains("long ago")))
        );

        let neither = agent(true, playing(json!({}), |_, _| {}));
        let failure = driver(&neither).open(&earlier).err().expect("cannot");
        assert_eq!(
            failure.message,
            "Antigravity cannot continue an earlier session."
        );
    }

    #[test]
    fn not_signed_in_and_out_of_allowance_are_said_as_what_they_are() {
        let signed_out = agent(
            true,
            Arc::new(
                |frame, send| match frame.get("method").and_then(Value::as_str) {
                    Some("initialize") => {
                        send(json!({"id": frame["id"], "result": {"protocolVersion": 1}}));
                    }
                    Some("session/new") => send(json!({"id": frame["id"], "error": {
                    "code": -32000, "message": "Authentication required"}})),
                    _ => {}
                },
            ),
        );
        let failure = driver(&signed_out)
            .open(&spec(Role::Coding))
            .err()
            .expect("signed out");
        assert_eq!(failure.kind, FailureKind::SignedOut);
        assert!(failure.message.contains("Run `agy`"), "{}", failure.message);

        let spent = agent(
            true,
            playing(json!({}), |frame, send| {
                send(json!({"id": frame["id"], "error": {
                    "code": -32603, "message": "RESOURCE_EXHAUSTED: quota exceeded for this plan"}}));
            }),
        );
        let driver = driver(&spent);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let events = collect(&session.send("hello", "").expect("a turn").events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        let Outcome::Failed(failure) = &finish.outcome else {
            panic!("not a failure");
        };
        assert_eq!(failure.kind, FailureKind::Quota);
        assert!(
            failure
                .message
                .contains("does not switch to another account")
        );

        let newer = agent(
            true,
            Arc::new(|frame, send| {
                if frame.get("method").and_then(Value::as_str) == Some("initialize") {
                    send(json!({"id": frame["id"], "result": {"protocolVersion": 2}}));
                }
            }),
        );
        let failure = AcpDriver::with_launcher(ANTIGRAVITY, Arc::clone(&newer.launcher))
            .open(&spec(Role::Coding))
            .err()
            .expect("another version");
        assert_eq!(failure.kind, FailureKind::Protocol);
    }

    #[test]
    fn a_message_added_to_a_running_turn_is_another_prompt_and_the_turn_ends_once() {
        let first = Arc::new(Mutex::new(Value::Null));
        let fake = agent(
            true,
            playing(json!({}), move |frame, send| {
                let words = frame["params"]["prompt"][0]["text"]
                    .as_str()
                    .unwrap_or_default();
                if words == "start" {
                    *lock(&first) = frame["id"].clone();
                    said(send, "m1", "Working.");
                } else {
                    // The agent sets the first prompt aside and answers
                    // the one that joined it.
                    send(json!({"id": *lock(&first), "result": {"stopReason": "cancelled"}}));
                    said(send, "m2", "Tests too.");
                    ended(send, frame, "end_turn");
                }
            }),
        );
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("start", "").expect("a turn");
        next(&running.events, |event| matches!(event, Event::Text(_)));
        running.control.steer("also run the tests").expect("added");
        let events = collect(&running.events);
        assert_eq!(fake.frames("session/prompt").len(), 2);
        let ends = events
            .iter()
            .filter(|event| matches!(event, Event::Finished(_)))
            .count();
        assert_eq!(ends, 1);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        // Nobody stopped the turn: the prompt that was set aside does not
        // make it a cancelled one.
        assert_eq!(finish.outcome, Outcome::Completed);
        assert!(events.contains(&Event::Text("\n\nTests too.".to_owned())));
    }

    #[test]
    fn an_agent_that_exits_ends_the_turn_with_what_it_last_wrote() {
        let fake = agent(true, playing(json!({}), |_, _| {}));
        let driver = driver(&fake);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("hello", "").expect("a turn");
        fake.await_frame("session/prompt");
        // Closing the agent's side of the pipes is the agent exiting.
        driver
            .runs
            .asking
            .lock()
            .expect("lock")
            .as_ref()
            .expect("an agent")
            .connection
            .stop();
        drop(fake);
        let events = collect(&running.events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert!(matches!(finish.outcome, Outcome::Failed(_)));
    }

    #[test]
    fn the_program_is_found_where_it_is_said_to_be_on_the_path_or_where_it_installs() {
        let home = std::env::temp_dir().join(format!(
            "goshcoder-agy-{}-{}",
            std::process::id(),
            agents_rpc::now_millis()
        ));
        let bin = home.join(".local").join("bin");
        std::fs::create_dir_all(&bin).expect("directory");
        let program = bin.join("agy");
        std::fs::write(&program, "#!/bin/sh\n").expect("program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        }
        // Not on PATH, but where the installer puts it.
        let home_text = home.to_string_lossy().into_owned();
        let installed = |name: &str| match name {
            "PATH" => Some("/nonexistent".to_owned()),
            "HOME" => Some(home_text.clone()),
            _ => None,
        };
        assert_eq!(find_binary(installed), Some(program));
        assert!(agents::installed(PROVIDER_ID, &installed));
        let nowhere = |name: &str| (name == "PATH").then(|| "/nonexistent".to_owned());
        assert_eq!(find_binary(nowhere), None);
        assert!(!agents::installed(PROVIDER_ID, &nowhere));
        let said = |name: &str| (name == BINARY_ENVIRONMENT).then(|| "/opt/agy/agy".to_owned());
        assert_eq!(find_binary(said), Some(PathBuf::from("/opt/agy/agy")));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_models_the_agent_lists_are_noted_when_a_session_opens() {
        let fake = agent(
            true,
            playing(json!({}), |frame, send| ended(send, frame, "end_turn")),
        );
        let noted = Arc::new(Mutex::new(Vec::new()));
        let notes: agents::ModelNotes = {
            let noted = Arc::clone(&noted);
            Arc::new(move |provider, models| {
                lock(&noted).push((provider.to_owned(), models.to_vec()));
            })
        };
        let driver = driver(&fake).noting(notes);
        driver.open(&spec(Role::Coding)).expect("a session");
        assert_eq!(
            *lock(&noted),
            [(
                PROVIDER_ID.to_owned(),
                vec![
                    ("gemini-flash".to_owned(), "Gemini Flash".to_owned()),
                    ("gemini-pro".to_owned(), "Gemini Pro".to_owned())
                ]
            )]
        );
    }

    #[test]
    fn acp_separates_context_from_session_tokens_and_handles_optional_quota_honestly() {
        // 1. Standard ACP agent WITHOUT agentCapabilities.quota: allowance stays None (Unavailable),
        //    supports_allowance_refresh() is false, and usage_update is never conflated into SessionTokens.
        {
            let fake = agent(
                true,
                playing(json!({}), |frame, send| {
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "s1",
                            "update": {"sessionUpdate": "usage_update", "used": 18_000, "size": 256_000}
                        }
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": {
                            "stopReason": "end_turn",
                            "usage": {"inputTokens": 40_000, "outputTokens": 2_500, "totalTokens": 42_500}
                        }
                    }));
                }),
            );
            let drv = driver(&fake);
            assert!(!drv.supports_allowance_refresh());
            let mut session = drv.open(&spec(Role::Coding)).expect("session");
            let events = collect(&session.send("hi", "").expect("turn").events);
            assert!(events.iter().any(|e| matches!(
                e,
                Event::Context(ctx) if ctx.occupancy == ContextOccupancy::Measured(18_000) && ctx.window == Some(256_000)
            )));
            assert!(events.iter().any(|e| matches!(
                e,
                Event::SessionTokens(t) if t.effective_total() == 42_500
            )));
            assert!(!drv.supports_allowance_refresh());
            assert!(drv.allowance().is_none());
        }

        // 2. When an ACP agent officially emits a quota payload, parse_acp_quota parses it
        //    without fabricating missing fields.
        let now_ms = now_epoch_ms();
        let parsed = parse_acp_quota(
            COPILOT_PROVIDER_ID,
            &json!({
                "plan": "pro",
                "windows": [
                    {"label": "monthly", "usedPercent": 27.0, "resetsAt": (now_ms / 1_000) + 86400}
                ]
            }),
            now_ms,
        )
        .expect("parsed quota");
        assert_eq!(parsed.kind, AllowanceKind::Reported);
        assert_eq!(parsed.plan_label.as_deref(), Some("pro"));
        assert_eq!(parsed.windows.len(), 1);
        assert_eq!(parsed.windows[0].remaining_percent, Some(73.0));
        assert!(parse_acp_quota(COPILOT_PROVIDER_ID, &json!({}), now_ms).is_none());
    }

    #[test]
    fn acp_stale_initial_quota_status_does_not_clobber_newer_push_or_clear() {
        let now_secs = now_epoch_ms() / 1_000;

        // 1. Delayed startup `quota/status` must not overwrite a newer
        //    `quota/status_update` push.
        {
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = agent(
                true,
                Arc::new(
                    move |frame, send| match frame.get("method").and_then(Value::as_str) {
                        Some("quota/status") => {
                            let id = frame["id"].clone();
                            let send = Arc::clone(send);
                            let seen = read_seen_tx.clone();
                            let rx = Arc::clone(&release_rx);
                            thread::spawn(move || {
                                let _ = seen.send(());
                                let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                                send(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "plan": "pro",
                                        "windows": [{"label": "monthly", "usedPercent": 20.0, "resetsAt": now_secs + 86400}]
                                    }
                                }));
                            });
                        }
                        _ => playing(json!({"quota": true}), move |frame, send| {
                            send(json!({
                                "jsonrpc": "2.0",
                                "method": "quota/status_update",
                                "params": {
                                    "plan": "pro",
                                    "windows": [{"label": "monthly", "usedPercent": 27.0, "resetsAt": now_secs + 86400}]
                                }
                            }));
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": frame["id"],
                                "result": {"stopReason": "end_turn"}
                            }));
                        })(frame, send),
                    },
                ),
            );
            let drv = driver(&fake);
            let mut session = drv.open(&spec(Role::Coding)).expect("session");
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup quota/status arrived");
            let _ = collect(&session.send("hi", "").expect("turn").events);
            assert_eq!(
                drv.allowance().expect("push snapshot").windows[0].remaining_percent,
                Some(73.0)
            );
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert_eq!(
                drv.allowance().expect("acp allowance").windows[0].remaining_percent,
                Some(73.0),
                "stale startup quota/status must never overwrite newer quota/status_update"
            );
        }

        // 2. Delayed startup `quota/status` must not resurrect a cleared snapshot.
        {
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = agent(
                true,
                Arc::new(
                    move |frame, send| match frame.get("method").and_then(Value::as_str) {
                        Some("quota/status") => {
                            let id = frame["id"].clone();
                            let send = Arc::clone(send);
                            let seen = read_seen_tx.clone();
                            let rx = Arc::clone(&release_rx);
                            thread::spawn(move || {
                                let _ = seen.send(());
                                let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                                send(json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "plan": "pro",
                                        "windows": [{"label": "monthly", "usedPercent": 20.0, "resetsAt": now_secs + 86400}]
                                    }
                                }));
                            });
                        }
                        _ => playing(json!({"quota": true}), |frame, send| {
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": frame["id"],
                                "result": {"stopReason": "end_turn"}
                            }));
                        })(frame, send),
                    },
                ),
            );
            let drv = driver(&fake);
            let _session = drv.open(&spec(Role::Coding)).expect("session");
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup quota/status arrived");
            drv.clear_allowance();
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert!(
                drv.allowance().is_none(),
                "stale startup quota/status must never resurrect cleared allowance"
            );
        }
    }
}
