//! Local `computer-use-linux` MCP integration.
//!
//! This module owns binary discovery, process lifetime, JSON-RPC framing, and
//! the model-facing proxy behavior; session start (`runtime.rs`) registers
//! [`agent_tool`] when the binary is installed.
//!
//! Adapted from `@avifen/computer-use-linux` (formerly
//! `@agent-sh/computer-use-linux`) 0.7.67: its native Pi extension
//! (`pi/extension/index.ts`), the MCP client it bundles
//! (`pi/extension/mcp-client.ts`), and the bundled skill's operating
//! procedure (`skills/computer-use-linux/SKILL.md`).

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

// std links libc, so kill(2) is reachable without a crate.
#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

#[cfg(unix)]
const SIGTERM: i32 = 15;

/// Upstream npm package name used in notices and installation guidance. The
/// package moved from `@agent-sh/computer-use-linux`, which stays at 0.7.64;
/// the command and the crate keep the name `computer-use-linux`.
pub const PACKAGE_NAME: &str = "@avifen/computer-use-linux";
/// MCP server key and executable name.
pub const SERVER_NAME: &str = "computer-use-linux";
/// Environment override checked before `PATH`.
pub const BINARY_ENV_VAR: &str = "COMPUTER_USE_LINUX_BIN";
/// Per-request deadline override in milliseconds, as upstream's Pi extension
/// reads it (`pi/extension/index.ts` `requestTimeoutMs`).
pub const TIMEOUT_ENV_VAR: &str = "COMPUTER_USE_LINUX_TIMEOUT_MS";
/// Model-visible proxy name prefix used by pi-compatible hosts.
pub const TOOL_NAME_PREFIX: &str = "computer_use_linux_";
/// Installation guidance when binary discovery fails.
pub const INSTALL_HINT: &str = "Install it with 'npm install -g @avifen/computer-use-linux' \
or 'cargo install computer-use-linux', or set COMPUTER_USE_LINUX_BIN to its absolute path.";

/// Maximum accepted size of an existing `mcp.json` when looking for a
/// leftover registration.
pub const MAX_MCP_CONFIG_BYTES: usize = 4 << 20;
/// Maximum encoded JSON-RPC request size.
pub const MAX_REQUEST_BYTES: usize = 8 << 20;
/// Maximum size of one newline-delimited server response.
pub const MAX_RESPONSE_LINE_BYTES: usize = 64 << 20;
/// Maximum text copied into a model tool result.
pub const MAX_TEXT_OUTPUT_BYTES: usize = 50 << 10;
/// Images kept from one tool result, as upstream's Pi extension keeps them
/// (`MAX_RESULT_IMAGES`); later ones are dropped with a notice.
pub const MAX_RESULT_IMAGES: usize = 4;
/// Decoded image bytes kept from one tool result (`MAX_RESULT_IMAGE_BYTES`
/// upstream). The server defaults screenshots to 2 MiB and caps them at 4 MiB;
/// an image over the remaining budget is dropped with a notice instead of
/// failing the whole call.
pub const MAX_RESULT_IMAGE_BYTES: usize = 2 << 20;

/// Protocol version upstream's own client negotiates. The server answers
/// 2024-11-05 through 2025-11-25 with the client's version.
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_SKIPPED_MESSAGES: usize = 1_024;
const RESPONSE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long a stopped server's stderr gets to drain into the error message.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(250);
/// SIGTERM-to-SIGKILL grace, matching the MCP SDK stdio transport that
/// upstream's Pi client bundles.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);
/// Server stderr kept for error messages (`stderrTail` in upstream's
/// `mcp-client.ts`).
const STDERR_TAIL_BYTES: usize = 8 << 10;
/// Upper bound on the `instructions` kept from `initialize`.
const MAX_INSTRUCTIONS_BYTES: usize = 32 << 10;
const MAX_SEARCH_RESULTS: usize = 8;
const MAX_SCHEMA_DEPTH: usize = 8;
const NOT_REPLAYED: &str = "The call ended without a confirmed result and was not replayed. \
Verify the current UI state and call get_app_state again before retrying an element-based action.";

/// Errors from configuration, process control, or the MCP protocol.
#[derive(Debug)]
pub enum ComputerUseError {
    Io(io::Error),
    Json(serde_json::Error),
    InvalidConfiguration(String),
    InvalidInput(String),
    Protocol(String),
    Rpc {
        code: i64,
        message: String,
    },
    Timeout {
        operation: String,
        stderr: Option<String>,
    },
    /// The server exited or its output became unreadable mid-request.
    Disconnected {
        operation: String,
        message: String,
        stderr: Option<String>,
    },
    Cancelled,
    ToolFailed(String),
}

fn stderr_suffix(stderr: Option<&str>) -> String {
    stderr.map_or_else(String::new, |stderr| format!(" (server stderr: {stderr})"))
}

impl fmt::Display for ComputerUseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Json(error) => write!(formatter, "JSON error: {error}"),
            Self::InvalidConfiguration(message) => formatter.write_str(message),
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::Protocol(message) => write!(formatter, "{SERVER_NAME}: {message}"),
            Self::Rpc { code, message } => {
                write!(formatter, "{SERVER_NAME}: {message} (code {code})")
            }
            Self::Timeout { operation, stderr } => write!(
                formatter,
                "{SERVER_NAME} timed out during {operation}{}",
                stderr_suffix(stderr.as_deref())
            ),
            Self::Disconnected {
                operation,
                message,
                stderr,
            } => write!(
                formatter,
                "{SERVER_NAME} stopped during {operation}: {message}{}",
                stderr_suffix(stderr.as_deref())
            ),
            Self::Cancelled => formatter.write_str("computer-use operation was cancelled"),
            Self::ToolFailed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ComputerUseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ComputerUseError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for ComputerUseError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

pub type Result<T> = std::result::Result<T, ComputerUseError>;

/// Locates the server binary.
///
/// Follows upstream's Pi lookup (`localLaunch`/`pathLaunch` in
/// `pi/extension/index.ts`): `COMPUTER_USE_LINUX_BIN` counts only as an
/// absolute path to an executable, and `PATH` entries that are empty or
/// relative are skipped, because either would resolve against the project
/// directory the agent runs in and could launch a binary planted there. The
/// package-bundled binary has no native equivalent; `~/.local/bin` (where
/// upstream's `install.sh` puts it) is a GoshCoder addition for sessions
/// whose `PATH` lacks it.
pub fn find_binary() -> Option<PathBuf> {
    find_binary_from(|name| env::var_os(name))
}

/// Testable variant of [`find_binary`] with an injected environment reader.
pub fn find_binary_from<F>(getenv: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(override_path) = getenv(BINARY_ENV_VAR)
        .filter(|value| !value.as_os_str().is_empty())
        .map(PathBuf::from)
        && override_path.is_absolute()
        && is_executable_file(&override_path)
    {
        return Some(override_path);
    }

    if let Some(path) = getenv("PATH") {
        for directory in env::split_paths(&path) {
            if !directory.is_absolute() {
                continue;
            }
            let candidate = directory.join(SERVER_NAME);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    let home = getenv("HOME").or_else(|| getenv("USERPROFILE"));
    if let Some(home) = home.map(PathBuf::from).filter(|home| home.is_absolute()) {
        let candidate = home.join(".local").join("bin").join(SERVER_NAME);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Converts a raw MCP name such as `doctor` into the model-facing name.
pub fn prefixed_tool_name(raw_name: &str) -> String {
    format!("{TOOL_NAME_PREFIX}{raw_name}")
}

/// Accepts either a model-facing prefixed tool name or a raw MCP name.
pub fn raw_tool_name(name: &str) -> &str {
    name.strip_prefix(TOOL_NAME_PREFIX).unwrap_or(name)
}

/// Whether an MCP config file holds a `computer-use-linux` server entry.
///
/// The file is only read. Upstream stopped registering the server in
/// `mcp.json` when its Pi integration became native (v0.5.0) and now only
/// looks for a leftover entry to point the user at it
/// (`hasLegacyRegistration` in `pi/extension/index.ts`). GoshCoder reads the
/// file for the user's own servers (`crate::mcp_config`) but never starts
/// an entry by this server's name from it, so one an earlier release wrote
/// is reported, never rewritten, and the server is never registered twice.
/// Unreadable, oversized, or malformed files count as no entry.
pub fn has_legacy_registration(config_path: impl AsRef<Path>) -> bool {
    let Ok(file) = File::open(config_path.as_ref()) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() || metadata.len() > MAX_MCP_CONFIG_BYTES as u64 {
        return false;
    }
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_MCP_CONFIG_BYTES as u64 + 1);
    if limited.read_to_end(&mut bytes).is_err() || bytes.len() > MAX_MCP_CONFIG_BYTES {
        return false;
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .as_ref()
        .and_then(|config| config.get("mcpServers"))
        .and_then(|servers| servers.get(SERVER_NAME))
        .is_some_and(Value::is_object)
}

/// Cooperative cancellation abstraction for callers outside the agent runtime.
pub trait Cancellation: Send + Sync {
    fn is_cancelled(&self) -> bool;
}

/// Cancellation implementation for callers that do not need cancellation.
#[derive(Debug, Default)]
pub struct NeverCancelled;

impl Cancellation for NeverCancelled {
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Variables the server process receives, plus every `LC_*` one; everything
/// else in GoshCoder's environment (provider keys among it) stays out of the
/// desktop process. The list is upstream's `FORWARDED_ENVIRONMENT`
/// (`pi/extension/index.ts`, kept complete against the server by its
/// `scripts/check_env_forwarding.py`) plus the switches for the opt-in REPL
/// and completion tools, which upstream leaves out only because its Pi tool
/// catalog is pinned; GoshCoder reads the catalog from the server.
pub const FORWARDED_ENVIRONMENT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "TMPDIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_DESKTOP",
    "XDG_DATA_DIRS",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "DESKTOP_SESSION",
    "GDMSESSION",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "NIRI_SOCKET",
    "UMBRIEL_SOCKET",
    "I3SOCK",
    "SWAYSOCK",
    "YDOTOOL_SOCKET",
    "GSETTINGS_SCHEMA_DIR",
    "GIO_EXTRA_MODULES",
    "GI_TYPELIB_PATH",
    "LD_LIBRARY_PATH",
    "NIX_LD",
    "NIX_LD_LIBRARY_PATH",
    "RUST_LOG",
    "COMPUTER_USE_LINUX_AGENT_NAME",
    "COMPUTER_USE_LINUX_COSMIC_HELPER",
    "COMPUTER_USE_LINUX_DEVTOOLS",
    "COMPUTER_USE_LINUX_ENABLE_REPL",
    "COMPUTER_USE_LINUX_ENABLE_SHELL",
    "COMPUTER_USE_LINUX_FORCE_PORTAL_KEYBOARD",
    "COMPUTER_USE_LINUX_FORCE_PORTAL_POINTER",
    "COMPUTER_USE_LINUX_FORCE_XDOTOOL_KEYBOARD",
    "COMPUTER_USE_LINUX_FORCE_YDOTOOL_KEYBOARD",
    "COMPUTER_USE_LINUX_FORCE_YDOTOOL_POINTER",
    "COMPUTER_USE_LINUX_HYPRLAND_BACKGROUND",
    "COMPUTER_USE_LINUX_INDICATOR",
    "COMPUTER_USE_LINUX_INDICATOR_BIN",
    "COMPUTER_USE_LINUX_INDICATOR_HIDE_TEXT",
    "COMPUTER_USE_LINUX_NODE_BIN",
    "COMPUTER_USE_LINUX_NOTIFY_ON_COMPLETE",
    "COMPUTER_USE_LINUX_PERSIST_REMOTE_DESKTOP",
    "COMPUTER_USE_LINUX_PORTAL_SCROLL_INVERT",
    "COMPUTER_USE_LINUX_REPL_ONLY",
    "COMPUTER_USE_LINUX_SCREENSHOT_BACKEND",
    "COMPUTER_USE_LINUX_XDOTOOL_TYPE_DELAY_MS",
    "CU_DISABLE_ABS_POINTER",
    "PIXELFLUX_CU",
    "PIXELFLUX_CU_TOKEN",
];

/// `PATH` for a server whose inherited one has no absolute entry left.
const SAFE_CHILD_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// The environment a server is started with, built from `variables` (the
/// current process environment in production). `PATH` keeps only absolute
/// entries, as upstream's `runtimeEnvironment` does.
pub fn forwarded_environment<I>(variables: I) -> BTreeMap<OsString, OsString>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut forwarded = variables
        .into_iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                FORWARDED_ENVIRONMENT.contains(&name) || name.starts_with("LC_")
            })
        })
        .collect::<BTreeMap<_, _>>();
    let path = forwarded
        .get(OsStr::new("PATH"))
        .and_then(|path| {
            env::join_paths(env::split_paths(path).filter(|dir| dir.is_absolute())).ok()
        })
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| OsString::from(SAFE_CHILD_PATH));
    forwarded.insert(OsString::from("PATH"), path);
    forwarded
}

/// Process command used to launch an MCP server.
#[derive(Clone, Debug)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Explicit additions on top of [`forwarded_environment`].
    pub environment: BTreeMap<OsString, OsString>,
}

impl ServerCommand {
    pub fn new<I, A>(program: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: Into<OsString>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            environment: BTreeMap::new(),
        }
    }

    /// Adds or replaces one environment variable beyond the forwarded set.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.insert(key.into(), value.into());
        self
    }
}

/// Time bounds for initialization and regular tool calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionTimeouts {
    pub initialization: Duration,
    pub call: Duration,
}

impl Default for SessionTimeouts {
    /// Initialization gets upstream's 60 s: the npm wrapper downloads its
    /// binary on first launch when npm skipped the install script, and that
    /// happens inside `initialize`. Calls keep GoshCoder's longer 120 s,
    /// which covers `run_shell`'s own 120 s ceiling.
    fn default() -> Self {
        Self {
            initialization: Duration::from_secs(60),
            call: Duration::from_secs(120),
        }
    }
}

impl SessionTimeouts {
    /// Applies [`TIMEOUT_ENV_VAR`] from the process environment.
    pub fn from_env() -> Self {
        Self::from_env_value(env::var_os(TIMEOUT_ENV_VAR).as_deref())
    }

    /// A positive, finite millisecond value bounds every request, as
    /// upstream's single `requestTimeoutMs` does; anything else keeps the
    /// defaults.
    pub fn from_env_value(value: Option<&OsStr>) -> Self {
        value
            .and_then(OsStr::to_str)
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|millis| millis.is_finite() && *millis > 0.0)
            .and_then(|millis| Duration::try_from_secs_f64(millis / 1000.0).ok())
            .map_or_else(Self::default, |timeout| Self {
                initialization: timeout,
                call: timeout,
            })
    }
}

/// One MCP entry returned by `tools/list`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Option<ToolAnnotations>,
}

/// Optional MCP safety annotations attached to a tool.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ToolAnnotations {
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: Option<bool>,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: Option<bool>,
    #[serde(default, rename = "idempotentHint")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, rename = "openWorldHint")]
    pub open_world_hint: Option<bool>,
}

/// One content item returned by `tools/call`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct McpContentItem {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

/// Decoded MCP `tools/call` result.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct McpCallResult {
    #[serde(default)]
    pub content: Vec<McpContentItem>,
    #[serde(default, rename = "isError")]
    pub is_error: bool,
    #[serde(default, rename = "structuredContent")]
    pub structured_content: Option<Value>,
}

/// The last bytes a server wrote to stderr, appended to transport errors the
/// way upstream's client does (`enrichError`): a server that fails to start
/// (no session bus, a missing binary behind the npm wrapper) says why there.
#[derive(Default)]
struct StderrTail {
    state: Mutex<StderrTailState>,
}

#[derive(Default)]
struct StderrTailState {
    bytes: Vec<u8>,
    done: bool,
}

impl StderrTail {
    fn push(&self, chunk: &[u8]) {
        let mut state = lock(&self.state);
        state.bytes.extend_from_slice(chunk);
        let excess = state.bytes.len().saturating_sub(STDERR_TAIL_BYTES);
        if excess > 0 {
            state.bytes.drain(..excess);
        }
    }

    fn finish(&self) {
        lock(&self.state).done = true;
    }

    fn wait_until_drained(&self, grace: Duration) {
        let deadline = Instant::now() + grace;
        while !lock(&self.state).done && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn text(&self) -> Option<String> {
        let state = lock(&self.state);
        let text = String::from_utf8_lossy(&state.bytes);
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// What the persistent stdout reader hands to the waiting request. The
/// channel disconnecting means stdout reached end of file.
enum ReaderEvent {
    Response(Map<String, Value>),
    Failed(String),
}

struct ServerProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    events: mpsc::Receiver<ReaderEvent>,
    stderr: Arc<StderrTail>,
}

#[derive(Default)]
struct SessionState {
    server: Option<ServerProcess>,
    next_id: u64,
    tools: Option<Vec<McpTool>>,
    instructions: Option<String>,
}

/// Lazily spawned, serialized stdio connection to one MCP server process.
///
/// Clones share one mutex and therefore one process. A full request/response
/// cycle holds that mutex, which is intentional: desktop input is stateful.
/// One reader thread per process routes responses by id, so a request that
/// is cancelled or times out is abandoned with `notifications/cancelled`
/// while the process, its cached accessibility snapshot, and any portal
/// grant stay alive; its late reply is discarded. Upstream's client behaves
/// the same way, and GNOME asks for remote-desktop consent again for every
/// new server process.
#[derive(Clone)]
pub struct McpSession {
    command: ServerCommand,
    timeouts: SessionTimeouts,
    state: Arc<Mutex<SessionState>>,
}

impl McpSession {
    /// Prepares a normal `computer-use-linux mcp` session without spawning
    /// it, with deadlines from [`TIMEOUT_ENV_VAR`] when set.
    pub fn new(binary_path: impl Into<PathBuf>) -> Self {
        Self::from_command(ServerCommand::new(binary_path, ["mcp"]))
            .with_timeouts(SessionTimeouts::from_env())
    }

    /// Prepares a session from a fully specified process command.
    pub fn from_command(command: ServerCommand) -> Self {
        Self {
            command,
            timeouts: SessionTimeouts::default(),
            state: Arc::new(Mutex::new(SessionState::default())),
        }
    }

    /// Replaces the request deadlines. Useful for controlled test or UI bounds.
    pub fn with_timeouts(mut self, timeouts: SessionTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Explicitly terminates the child process and clears the tool cache.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        stop_server(&mut state);
    }

    /// The `instructions` the running server returned from `initialize`.
    pub fn instructions(&self) -> Option<String> {
        lock(&self.state).instructions.clone()
    }

    /// Lists and caches server tools using a non-cancellable request.
    pub fn tools(&self) -> Result<Vec<McpTool>> {
        self.tools_with(&NeverCancelled)
    }

    /// Lists and caches server tools.
    pub fn tools_with<C: Cancellation + ?Sized>(&self, cancellation: &C) -> Result<Vec<McpTool>> {
        let mut state = lock(&self.state);
        self.ensure_started_locked(&mut state, cancellation)?;
        if let Some(tools) = &state.tools {
            return Ok(tools.clone());
        }

        let response = self.round_trip_locked(
            &mut state,
            "tools/list",
            None,
            self.timeouts.initialization,
            cancellation,
        )?;
        let decoded: ToolsListResponse = match serde_json::from_value(response) {
            Ok(decoded) => decoded,
            Err(error) => {
                stop_server(&mut state);
                return Err(ComputerUseError::Protocol(format!(
                    "decode tools/list: {error}"
                )));
            }
        };
        if decoded.tools.iter().any(|tool| tool.name.trim().is_empty()) {
            stop_server(&mut state);
            return Err(ComputerUseError::Protocol(
                "tools/list returned a tool with an empty name".to_owned(),
            ));
        }
        state.tools = Some(decoded.tools.clone());
        Ok(decoded.tools)
    }

    /// Calls a tool using a non-cancellable request.
    pub fn call(&self, name: &str, arguments: Map<String, Value>) -> Result<McpCallResult> {
        self.call_with(&NeverCancelled, name, arguments)
    }

    /// Calls one MCP tool. Calls are serialized across all session clones.
    pub fn call_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult> {
        if name.trim().is_empty() {
            return Err(ComputerUseError::InvalidInput(
                "MCP tool name cannot be empty".to_owned(),
            ));
        }

        let mut state = lock(&self.state);
        self.ensure_started_locked(&mut state, cancellation)?;
        let response = self.round_trip_locked(
            &mut state,
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
            self.timeouts.call,
            cancellation,
        )?;
        match serde_json::from_value(response) {
            Ok(decoded) => Ok(decoded),
            Err(error) => {
                stop_server(&mut state);
                Err(ComputerUseError::Protocol(format!(
                    "decode tools/call: {error}"
                )))
            }
        }
    }

    fn ensure_started_locked<C: Cancellation + ?Sized>(
        &self,
        state: &mut SessionState,
        cancellation: &C,
    ) -> Result<()> {
        if cancellation.is_cancelled() {
            return Err(ComputerUseError::Cancelled);
        }

        if let Some(server) = state.server.as_mut() {
            match server.child.try_wait() {
                Ok(None) => return Ok(()),
                Ok(Some(_)) => {
                    stop_server(state);
                }
                Err(error) => {
                    stop_server(state);
                    return Err(error.into());
                }
            }
        }

        state.server = Some(self.spawn_server()?);
        state.next_id = 0;
        state.tools = None;
        state.instructions = None;

        let initialized = self.round_trip_locked(
            state,
            "initialize",
            Some(json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                // The server's on-screen indicator names the driving agent
                // from clientInfo, preferring `title` for unknown clients.
                "clientInfo": {
                    "name": "goshcoder",
                    "title": "GoshCoder",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            })),
            self.timeouts.initialization,
            cancellation,
        );
        let initialized = match initialized {
            Ok(result) => result,
            Err(error) => {
                stop_server(state);
                return Err(error);
            }
        };
        if initialized
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            stop_server(state);
            return Err(ComputerUseError::Protocol(
                "initialize returned no protocolVersion".to_owned(),
            ));
        }
        state.instructions = initialized
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|instructions| !instructions.is_empty())
            .map(|instructions| truncate_utf8(instructions, MAX_INSTRUCTIONS_BYTES).to_owned());
        if let Err(error) = self.write_notification_locked(state, "notifications/initialized", None)
        {
            let stderr = stop_server(state);
            return Err(disconnected("initialize", error, stderr));
        }
        Ok(())
    }

    fn spawn_server(&self) -> Result<ServerProcess> {
        let mut command = Command::new(&self.command.program);
        crate::process::detach_console(&mut command)
            .args(&self.command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .envs(forwarded_environment(env::vars_os()))
            .envs(&self.command.environment);

        let mut child = command.spawn()?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            terminate(&mut child);
            return Err(ComputerUseError::Protocol(
                "spawned server did not provide stdio pipes".to_owned(),
            ));
        };
        let tail = Arc::new(StderrTail::default());
        let (sender, events) = mpsc::channel();
        let spawned = spawn_stderr_drain(stderr, Arc::clone(&tail))
            .and_then(|()| spawn_stdout_reader(stdout, sender));
        if let Err(error) = spawned {
            drop(stdin);
            terminate(&mut child);
            return Err(error.into());
        }
        Ok(ServerProcess {
            child,
            stdin: Some(stdin),
            events,
            stderr: tail,
        })
    }

    fn round_trip_locked<C: Cancellation + ?Sized>(
        &self,
        state: &mut SessionState,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancellation: &C,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            return Err(ComputerUseError::Cancelled);
        }
        let id = state.next_id.checked_add(1).ok_or_else(|| {
            ComputerUseError::Protocol("JSON-RPC request id overflowed".to_owned())
        })?;
        state.next_id = id;

        match self.write_request_locked(state, id, method, params) {
            Ok(()) => {}
            Err(error @ ComputerUseError::InvalidInput(_)) => return Err(error),
            Err(error) => {
                let stderr = stop_server(state);
                return Err(disconnected(method, error, stderr));
            }
        }

        let expected_id = Value::from(id);
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        loop {
            if cancellation.is_cancelled() {
                self.cancel_request_locked(state, method, id, "cancelled by the user");
                return Err(ComputerUseError::Cancelled);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                self.cancel_request_locked(state, method, id, "timed out");
                let stderr = state
                    .server
                    .as_ref()
                    .and_then(|server| server.stderr.text());
                return Err(ComputerUseError::Timeout {
                    operation: method.to_owned(),
                    stderr,
                });
            };

            let event = match state.server.as_ref() {
                Some(server) => server
                    .events
                    .recv_timeout(remaining.min(RESPONSE_POLL_INTERVAL)),
                None => {
                    return Err(disconnected(method, "the server is not running", None));
                }
            };
            match event {
                Ok(ReaderEvent::Response(frame)) => {
                    // Replies to requests abandoned after a cancellation or
                    // timeout arrive late and are dropped here.
                    if frame.get("id") != Some(&expected_id) {
                        continue;
                    }
                    return match decode_response(frame) {
                        Ok(result) => Ok(result),
                        // JSON-RPC errors are valid responses and do not make
                        // a healthy session unusable.
                        Err(error @ ComputerUseError::Rpc { .. }) => Err(error),
                        Err(error) => {
                            let stderr = stop_server(state);
                            Err(with_stderr(error, stderr))
                        }
                    };
                }
                Ok(ReaderEvent::Failed(message)) => {
                    let stderr = stop_server(state);
                    return Err(disconnected(method, message, stderr));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let stderr = stop_server(state);
                    return Err(disconnected(
                        method,
                        "the server closed stdout before returning a response",
                        stderr,
                    ));
                }
            }
        }
    }

    /// Abandons a request the way the MCP SDK upstream's client bundles does
    /// on abort and timeout. The server cancels the call and releases its
    /// input locks and portal sessions; the process stays up.
    fn cancel_request_locked(&self, state: &mut SessionState, method: &str, id: u64, reason: &str) {
        // MCP forbids cancelling initialize; its caller stops the process.
        if method == "initialize" {
            return;
        }
        let params = json!({"requestId": id, "reason": reason});
        if self
            .write_notification_locked(state, "notifications/cancelled", Some(params))
            .is_err()
        {
            stop_server(state);
        }
    }

    fn write_request_locked(
        &self,
        state: &mut SessionState,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<()> {
        let mut request = Map::new();
        request.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        request.insert("id".to_owned(), Value::from(id));
        request.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            request.insert("params".to_owned(), params);
        }
        write_value_locked(state, Value::Object(request))
    }

    fn write_notification_locked(
        &self,
        state: &mut SessionState,
        method: &str,
        params: Option<Value>,
    ) -> Result<()> {
        let mut notification = Map::new();
        notification.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        notification.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            notification.insert("params".to_owned(), params);
        }
        write_value_locked(state, Value::Object(notification))
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        if Arc::strong_count(&self.state) == 1 {
            let mut state = lock(&self.state);
            stop_server(&mut state);
        }
    }
}

fn write_value_locked(state: &mut SessionState, value: Value) -> Result<()> {
    let mut encoded = serde_json::to_vec(&value)?;
    if encoded.len() > MAX_REQUEST_BYTES {
        return Err(ComputerUseError::InvalidInput(format!(
            "MCP request exceeds {} bytes",
            MAX_REQUEST_BYTES
        )));
    }
    encoded.push(b'\n');
    let stdin = state
        .server
        .as_mut()
        .and_then(|server| server.stdin.as_mut())
        .ok_or_else(|| ComputerUseError::Protocol("server stdin was unavailable".to_owned()))?;
    stdin.write_all(&encoded)?;
    stdin.flush()?;
    Ok(())
}

/// Stops the server, clears what belonged to it, and returns its stderr tail.
fn stop_server(state: &mut SessionState) -> Option<String> {
    state.tools = None;
    state.next_id = 0;
    state.instructions = None;
    let mut server = state.server.take()?;
    drop(server.stdin.take());
    terminate(&mut server.child);
    server.stderr.wait_until_drained(STDERR_DRAIN_GRACE);
    server.stderr.text()
}

/// Ends a server the way the MCP SDK's stdio transport does (closed stdin,
/// SIGTERM, SIGKILL after a grace period), so the server can release portal
/// sessions and helper processes before it goes.
fn terminate(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id())
        && pid > 0
    {
        // SAFETY: kill(2) takes two plain integers. The pid is our own child
        // and has not been reaped, so it cannot name another process.
        unsafe {
            kill(pid, SIGTERM);
        }
        let deadline = Instant::now() + TERMINATE_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_stderr_drain(mut stderr: ChildStderr, tail: Arc<StderrTail>) -> io::Result<()> {
    thread::Builder::new()
        .name("computer-use-mcp-stderr".to_owned())
        .spawn(move || {
            // Draining also keeps a chatty server from blocking on a full pipe.
            let mut buffer = [0_u8; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => tail.push(&buffer[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            tail.finish();
        })
        .map(drop)
}

fn spawn_stdout_reader(stdout: ChildStdout, sender: mpsc::Sender<ReaderEvent>) -> io::Result<()> {
    thread::Builder::new()
        .name("computer-use-mcp-reader".to_owned())
        .spawn(move || {
            let mut reader = BufReader::with_capacity(64 << 10, stdout);
            loop {
                match read_response_frame(&mut reader) {
                    Ok(Some(frame)) => {
                        if sender.send(ReaderEvent::Response(frame)).is_err() {
                            return;
                        }
                    }
                    // End of file: dropping the sender reports it.
                    Ok(None) => return,
                    Err(error) => {
                        let _ = sender.send(ReaderEvent::Failed(error.to_string()));
                        return;
                    }
                }
            }
        })
        .map(drop)
}

fn disconnected(
    operation: &str,
    message: impl fmt::Display,
    stderr: Option<String>,
) -> ComputerUseError {
    ComputerUseError::Disconnected {
        operation: operation.to_owned(),
        message: message.to_string(),
        stderr,
    }
}

fn with_stderr(error: ComputerUseError, stderr: Option<String>) -> ComputerUseError {
    match (error, stderr) {
        (ComputerUseError::Protocol(message), Some(stderr)) => {
            ComputerUseError::Protocol(format!("{message}{}", stderr_suffix(Some(&stderr))))
        }
        (error, _) => error,
    }
}

#[derive(Deserialize)]
struct ToolsListResponse {
    #[serde(default)]
    tools: Vec<McpTool>,
}

/// Reads the next JSON-RPC response object, skipping notifications and
/// server requests. Returns `None` at a clean end of file.
fn read_response_frame<R: BufRead>(reader: &mut R) -> Result<Option<Map<String, Value>>> {
    let mut malformed = 0;
    loop {
        let Some(line) = read_bounded_line(reader, MAX_RESPONSE_LINE_BYTES)? else {
            return Ok(None);
        };
        if line.is_empty() {
            continue;
        }
        // Only undecodable output counts toward the limit. Well-formed
        // notifications are legitimate traffic a busy server emits in any
        // quantity; the call deadline bounds those.
        let object = match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Object(object)) => object,
            _ => {
                malformed += 1;
                if malformed > MAX_SKIPPED_MESSAGES {
                    return Err(ComputerUseError::Protocol(
                        "too many malformed stdout messages".to_owned(),
                    ));
                }
                continue;
            }
        };
        if object.contains_key("method") || !object.contains_key("id") {
            continue;
        }
        return Ok(Some(object));
    }
}

fn decode_response(object: Map<String, Value>) -> Result<Value> {
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(ComputerUseError::Protocol(
            "matching response did not declare JSON-RPC 2.0".to_owned(),
        ));
    }
    if let Some(error) = object.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), ToOwned::to_owned);
        return Err(ComputerUseError::Rpc { code, message });
    }
    object.get("result").cloned().ok_or_else(|| {
        ComputerUseError::Protocol("matching response had neither result nor error".to_owned())
    })
}

/// Reads exactly one newline-delimited frame without allocating beyond `limit`.
fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let (consumed, completed) = {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "MCP response ended before its newline delimiter",
                ));
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(buffer.len(), |index| index + 1);
            if line.len().saturating_add(consumed) > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MCP response line exceeds the {limit}-byte limit"),
                ));
            }
            line.extend_from_slice(&buffer[..consumed]);
            (consumed, newline.is_some())
        };
        reader.consume(consumed);
        if completed {
            line.pop(); // newline
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

fn truncate_utf8(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Model-facing description for the `mcp` proxy tool. The procedure follows
/// the bundled skill's (`skills/computer-use-linux/SKILL.md`, Procedure and
/// Pitfalls) and the server's `initialize` instructions.
pub const TOOL_DESCRIPTION: &str = "Observe and control the local Linux desktop through the \
computer-use-linux MCP server: accessibility trees, window targeting, screenshots, and input \
synthesis. Call {\"server\": \"computer-use-linux\"} to list the desktop tools and the server's \
instructions, {\"search\": \"...\"} to find one, and {\"tool\": \"computer_use_linux_<name>\", \
\"args\": {...}} to run it. Begin each desktop turn with get_app_state scoped to the target app \
(app_name_or_bundle_identifier, or window_id/pid/app_id/wm_class/title; an unscoped call returns \
the whole desktop tree and can flood context), with include_screenshot false when the tree is \
enough. Its readiness block names missing setup: run setup_accessibility or \
setup_window_targeting as it says, and doctor only for the full report. For large trees pass \
interactive_only true or tree_detail \"minimal\" and search the snapshot with get_tree_page \
(query, role, within) instead of requesting it again. Verify the intended window with \
list_windows or focused_window before targeted input. Prefer element_index or role/name/text \
selectors from the newest get_app_state over pixel coordinates, and pass that result's \
snapshot_id (every new tree replaces the cached one). Give type_text and press_key explicit \
window or terminal targets. After a mutating action pass screenshot_after or include_tree on the \
call, or re-observe; a failed action (ok false) returns no observation. type_text success \
confirms dispatch only; only set_value verified true confirms field contents. Ask the user \
before actions that submit, delete, send, purchase, or overwrite. Desktop input is stateful, so \
never issue concurrent calls; a call that timed out or was cancelled was not replayed, so \
re-observe before retrying.";

/// JSON schema for the proxy's model-facing parameters.
pub fn proxy_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server": {
                "type": "string",
                "description": "List every tool of this MCP server and its instructions. The only available server is computer-use-linux."
            },
            "search": {
                "type": "string",
                "description": "Search desktop tools by name, capability, or description."
            },
            "tool": {
                "type": "string",
                "description": "Tool to call, for example computer_use_linux_get_app_state or computer_use_linux_screenshot. The bare MCP name also works."
            },
            "args": {
                "type": "object",
                "description": "Arguments for the selected tool, matching its MCP schema.",
                "additionalProperties": true
            }
        }
    })
}

/// Parsed model request to the MCP proxy.
#[derive(Clone, Debug, PartialEq)]
pub enum ProxyRequest {
    List {
        server: String,
    },
    Search(String),
    Call {
        tool: String,
        arguments: Map<String, Value>,
    },
    Help,
}

/// Parses the documented `mcp({server|search|tool,args})` input shapes.
pub fn parse_proxy_request(parameters: &Value) -> Result<ProxyRequest> {
    let object = parameters.as_object().ok_or_else(|| {
        ComputerUseError::InvalidInput("computer-use MCP parameters must be an object".to_owned())
    })?;

    if let Some(tool) = object.get("tool") {
        let tool = tool.as_str().ok_or_else(|| {
            ComputerUseError::InvalidInput("\"tool\" must be a string".to_owned())
        })?;
        if !tool.trim().is_empty() {
            let arguments = match object.get("args") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(arguments)) => arguments.clone(),
                Some(_) => {
                    return Err(ComputerUseError::InvalidInput(
                        "\"args\" must be an object".to_owned(),
                    ));
                }
            };
            return Ok(ProxyRequest::Call {
                tool: tool.to_owned(),
                arguments,
            });
        }
    }

    if let Some(search) = object.get("search") {
        let search = search.as_str().ok_or_else(|| {
            ComputerUseError::InvalidInput("\"search\" must be a string".to_owned())
        })?;
        if !search.trim().is_empty() {
            return Ok(ProxyRequest::Search(search.to_owned()));
        }
    }

    if let Some(server) = object.get("server") {
        let server = server.as_str().ok_or_else(|| {
            ComputerUseError::InvalidInput("\"server\" must be a string".to_owned())
        })?;
        if !server.trim().is_empty() {
            return Ok(ProxyRequest::List {
                server: server.to_owned(),
            });
        }
    }
    Ok(ProxyRequest::Help)
}

/// Image content extracted from an MCP tool response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageResult {
    pub data: String,
    pub mime_type: String,
}

/// Integration-neutral proxy result. The agent adapter converts this to
/// [`crate::llm::ContentBlock`] only when the host is ready to register it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProxyResult {
    pub text: String,
    pub images: Vec<ImageResult>,
    pub details: Option<Value>,
}

impl ProxyResult {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// Converts the result into the current application's LLM content types.
    pub fn llm_content(&self) -> Vec<crate::llm::ContentBlock> {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(crate::llm::ContentBlock::text(self.text.clone()));
        }
        content.extend(self.images.iter().map(|image| {
            crate::llm::ContentBlock::Image(crate::llm::ImageContent {
                data: image.data.clone(),
                mime_type: image.mime_type.clone(),
            })
        }));
        if content.is_empty() {
            content.push(crate::llm::ContentBlock::text("(no output)"));
        }
        content
    }
}

/// Native equivalent of pi-mcp-adapter's `mcp()` proxy, scoped to this server.
#[derive(Clone)]
pub struct ComputerUseTool {
    session: McpSession,
}

impl ComputerUseTool {
    pub fn new(session: McpSession) -> Self {
        Self { session }
    }

    /// Executes a proxy request without cancellation.
    pub fn execute(&self, parameters: &Value) -> Result<ProxyResult> {
        self.execute_with(parameters, &NeverCancelled, None)
    }

    /// Executes a request with caller-controlled cancellation and progress.
    pub fn execute_with<C: Cancellation + ?Sized>(
        &self,
        parameters: &Value,
        cancellation: &C,
        on_update: Option<&dyn Fn(String)>,
    ) -> Result<ProxyResult> {
        match parse_proxy_request(parameters)? {
            ProxyRequest::Call { tool, arguments } => {
                self.call_tool(cancellation, &tool, arguments, on_update)
            }
            ProxyRequest::Search(query) => self.search_tools(cancellation, &query),
            ProxyRequest::List { server } if server == SERVER_NAME => self.list_tools(cancellation),
            ProxyRequest::List { server } => Ok(ProxyResult::text(format!(
                "Unknown MCP server {server:?}. The only available server is {SERVER_NAME:?}."
            ))),
            ProxyRequest::Help => Ok(ProxyResult::text(format!(
                "Pass {{\"server\": \"{SERVER_NAME}\"}} to list the desktop tools, \
{{\"search\": \"...\"}} to find one, or {{\"tool\": \"computer_use_linux_<name>\", \
\"args\": {{...}}}} to call one."
            ))),
        }
    }

    /// Lists the tools after the server's own `initialize` instructions, the
    /// fullest statement of its operating procedure; they are shown on demand
    /// rather than in the always-present tool description.
    fn list_tools<C: Cancellation + ?Sized>(&self, cancellation: &C) -> Result<ProxyResult> {
        let tools = self.session.tools_with(cancellation)?;
        let mut lines = Vec::new();
        if let Some(instructions) = self.session.instructions() {
            lines.extend([
                format!("Server instructions from {SERVER_NAME}:"),
                instructions,
                String::new(),
            ]);
        }
        lines.extend([
            format!("{0} tool(s) from {SERVER_NAME}:", tools.len()),
            String::new(),
        ]);
        lines.extend(tools.iter().map(tool_line));
        Ok(ProxyResult::text(lines.join("\n")))
    }

    fn search_tools<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        query: &str,
    ) -> Result<ProxyResult> {
        let tools = self.session.tools_with(cancellation)?;
        let matches = search_matches(&tools, query);
        let Some(first) = matches.first() else {
            return Ok(ProxyResult::text(format!(
                "No desktop tools match {query:?}. Call {{\"server\": {SERVER_NAME:?}}} to list them all."
            )));
        };
        let lowered = query.trim().to_lowercase();
        let exact = first.name.to_lowercase() == raw_tool_name(&lowered);
        if matches.len() == 1 || exact {
            let mut text = describe_tool(first);
            if matches.len() > 1 {
                text.push_str("\n\nOther matches:\n");
                text.push_str(
                    &matches[1..]
                        .iter()
                        .map(|tool| tool_line(tool))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            return Ok(ProxyResult::text(text));
        }
        Ok(ProxyResult::text(
            matches
                .iter()
                .map(|tool| tool_line(tool))
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }

    fn call_tool<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        requested_name: &str,
        arguments: Map<String, Value>,
        on_update: Option<&dyn Fn(String)>,
    ) -> Result<ProxyResult> {
        let raw_name = raw_tool_name(requested_name).to_owned();
        let tools = self.session.tools_with(cancellation)?;
        if !tools.iter().any(|tool| tool.name == raw_name) {
            return Ok(ProxyResult::text(format!(
                "Tool {requested_name:?} not found. Call {{\"server\": {SERVER_NAME:?}}} to list the desktop tools."
            )));
        }
        if let Some(on_update) = on_update {
            on_update(format!("Calling {}...", prefixed_tool_name(&raw_name)));
        }

        let result = self.session.call_with(cancellation, &raw_name, arguments)?;
        call_result_to_proxy_result(&raw_name, result)
    }
}

/// Search vocabulary per tool, from upstream's `TOOL_ALIASES`
/// (`pi/extension/index.ts`), so capability words find the tool.
const TOOL_ALIASES: &[(&str, &[&str])] = &[
    ("activate_window", &["focus", "raise", "switch window"]),
    ("click", &["press button", "mouse"]),
    ("doctor", &["diagnose", "readiness", "health", "setup"]),
    ("drag", &["mouse drag"]),
    ("focused_window", &["active window", "focus"]),
    (
        "get_app_state",
        &["accessibility", "observe", "snapshot", "screen state"],
    ),
    (
        "get_tree_page",
        &["tree page", "more nodes", "spilled tree"],
    ),
    ("list_apps", &["applications", "processes"]),
    ("list_windows", &["windows", "titles"]),
    ("move_window", &["position window"]),
    (
        "perform_action",
        &["activate element", "press element", "toggle"],
    ),
    ("press_key", &["keyboard", "shortcut", "hotkey"]),
    ("resize_window", &["window size"]),
    ("run_shell", &["shell", "command", "terminal"]),
    ("screenshot", &["image", "screen capture"]),
    ("scroll", &["wheel", "page"]),
    ("set_value", &["input value", "text field", "slider"]),
    ("setup_accessibility", &["at-spi", "accessibility setup"]),
    (
        "setup_window_targeting",
        &["gnome extension", "window setup"],
    ),
    ("type_text", &["write text", "keyboard text"]),
];

/// Ranks tools against a query by upstream's `searchTools` scoring: the
/// whole query against the name, then each word against the name, aliases,
/// and description. A prefixed tool name counts as its raw name.
fn search_matches<'a>(tools: &'a [McpTool], query: &str) -> Vec<&'a McpTool> {
    let lowered = query.trim().to_lowercase();
    let normalized = raw_tool_name(&lowered);
    let tokens = normalized
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    let mut scored = tools
        .iter()
        .filter_map(|tool| {
            let name = tool.name.to_lowercase();
            let description = tool.description.to_lowercase();
            let aliases = TOOL_ALIASES
                .iter()
                .find(|(alias_name, _)| *alias_name == tool.name)
                .map(|(_, aliases)| aliases.join(" "))
                .unwrap_or_default();
            let mut score = 0_u32;
            if name == normalized {
                score += 100;
            }
            if !normalized.is_empty() && name.contains(normalized) {
                score += 40;
            }
            for token in &tokens {
                if name.contains(token) {
                    score += 12;
                }
                if aliases.contains(token) {
                    score += 8;
                }
                if description.contains(token) {
                    score += 3;
                }
            }
            (score > 0).then_some((score, tool))
        })
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(&right.1.name))
    });
    scored
        .into_iter()
        .take(MAX_SEARCH_RESULTS)
        .map(|(_, tool)| tool)
        .collect()
}

fn tool_line(tool: &McpTool) -> String {
    let description = compact_description(&tool.description);
    let mutability = tool.annotations.as_ref().map_or("", |annotations| {
        if annotations.read_only_hint == Some(true) {
            " [read-only]"
        } else if annotations.destructive_hint == Some(true) {
            " [destructive]"
        } else {
            " [mutating]"
        }
    });
    format!(
        "- `{}`{mutability}: {description}",
        prefixed_tool_name(&tool.name)
    )
}

fn compact_description(description: &str) -> String {
    let compact = collapse_whitespace(description);
    if compact.is_empty() {
        return "(no description)".to_owned();
    }
    if compact.chars().count() <= 120 {
        return compact;
    }
    format!("{}...", compact.chars().take(117).collect::<String>())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn describe_tool(tool: &McpTool) -> String {
    let mut lines = vec![format!("### {}", prefixed_tool_name(&tool.name))];
    if !tool.description.is_empty() {
        lines.push(tool.description.clone());
    }
    lines.extend([
        String::new(),
        "**Parameters:**".to_owned(),
        "```".to_owned(),
        format_input_schema(&tool.input_schema),
        "```".to_owned(),
    ]);
    lines.join("\n")
}

/// Renders the object properties of an MCP JSON schema, one per line.
///
/// The server's schemas come from schemars: optional fields are type lists
/// such as `["integer", "null"]`, and enumerations sit behind `$ref`s into
/// `$defs` or `anyOf`/`oneOf` alternatives. Those are resolved so the model
/// sees `integer` or `png | jpeg` rather than `any`.
pub fn format_input_schema(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return "(no parameters)".to_owned();
    };
    if properties.is_empty() {
        return "(no parameters)".to_owned();
    }
    let definitions = schema.get("$defs").or_else(|| schema.get("definitions"));
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    let mut names = properties.keys().collect::<Vec<_>>();
    names.sort_unstable();

    names
        .into_iter()
        .map(|name| {
            let property = &properties[name];
            let requirement = if required.contains(name.as_str()) {
                "required"
            } else {
                "optional"
            };
            let mut line = format!(
                "- {name} ({}, {requirement}",
                schema_type_summary(property, definitions, 0)
            );
            if let Some(default) = property.get("default").filter(|value| !value.is_null()) {
                line.push_str(", default ");
                line.push_str(&render_literal(default));
            }
            line.push(')');
            if let Some(description) = property
                .get("description")
                .and_then(Value::as_str)
                .map(collapse_whitespace)
                .filter(|description| !description.is_empty())
            {
                line.push_str(": ");
                line.push_str(&description);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn schema_type_summary(schema: &Value, definitions: Option<&Value>, depth: usize) -> String {
    if depth > MAX_SCHEMA_DEPTH {
        return "any".to_owned();
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        return reference
            .strip_prefix("#/$defs/")
            .or_else(|| reference.strip_prefix("#/definitions/"))
            .and_then(|name| definitions?.get(name))
            .map_or_else(
                || "any".to_owned(),
                |target| schema_type_summary(target, definitions, depth + 1),
            );
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && let Some(summary) = join_alternatives(
            values
                .iter()
                .filter(|value| !value.is_null())
                .map(render_literal),
        )
    {
        return summary;
    }
    if let Some(value) = schema.get("const") {
        return render_literal(value);
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(alternatives) = schema.get(key).and_then(Value::as_array)
            && let Some(summary) = join_alternatives(
                alternatives
                    .iter()
                    .filter(|alternative| {
                        alternative.get("type").and_then(Value::as_str) != Some("null")
                    })
                    .map(|alternative| schema_type_summary(alternative, definitions, depth + 1)),
            )
        {
            return summary;
        }
    }
    let types = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .filter(|kind| *kind != "null")
            .collect(),
        _ => Vec::new(),
    };
    join_alternatives(types.into_iter().map(|kind| {
        if kind == "array"
            && let Some(items) = schema.get("items")
        {
            format!(
                "array of {}",
                schema_type_summary(items, definitions, depth + 1)
            )
        } else {
            kind.to_owned()
        }
    }))
    .unwrap_or_else(|| "any".to_owned())
}

fn join_alternatives(parts: impl Iterator<Item = String>) -> Option<String> {
    let mut unique = Vec::<String>::new();
    for part in parts {
        if !unique.contains(&part) {
            unique.push(part);
        }
    }
    (!unique.is_empty()).then(|| unique.join(" | "))
}

fn render_literal(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Decoded size of base64 data, as upstream's `estimatedBase64Bytes`.
fn estimated_base64_bytes(data: &str) -> usize {
    let padding = if data.ends_with("==") {
        2
    } else {
        usize::from(data.ends_with('='))
    };
    (data.len().saturating_mul(3) / 4).saturating_sub(padding)
}

/// Converts a `tools/call` result like upstream's `convertMcpResult`: text in
/// order, images within [`MAX_RESULT_IMAGES`] and [`MAX_RESULT_IMAGE_BYTES`]
/// (the rest dropped with a notice), and `structuredContent` when nothing
/// else came back.
fn call_result_to_proxy_result(raw_name: &str, result: McpCallResult) -> Result<ProxyResult> {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    let mut image_bytes = 0_usize;
    let mut omitted_images = 0_usize;
    for item in result.content {
        if item.kind == "image" {
            let (Some(data), Some(mime_type)) = (item.data, item.mime_type) else {
                return Err(ComputerUseError::Protocol(format!(
                    "tools/call {raw_name:?} returned image content without data and mimeType"
                )));
            };
            if data.is_empty() || mime_type.is_empty() {
                return Err(ComputerUseError::Protocol(format!(
                    "tools/call {raw_name:?} returned empty image data or mimeType"
                )));
            }
            // The payload is forwarded to a model as an image block, so it
            // must actually be one.
            if !mime_type
                .get(.."image/".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
            {
                return Err(ComputerUseError::Protocol(format!(
                    "tools/call {raw_name:?} returned image content with mimeType {:?}",
                    mime_type.chars().take(64).collect::<String>()
                )));
            }
            let bytes = estimated_base64_bytes(&data);
            if images.len() >= MAX_RESULT_IMAGES
                || image_bytes.saturating_add(bytes) > MAX_RESULT_IMAGE_BYTES
            {
                omitted_images += 1;
                continue;
            }
            image_bytes += bytes;
            images.push(ImageResult { data, mime_type });
        } else if let Some(text) = item.text.filter(|text| !text.is_empty()) {
            text_parts.push(text);
        }
    }
    if text_parts.is_empty()
        && images.is_empty()
        && let Some(structured) = result.structured_content.filter(|value| !value.is_null())
    {
        text_parts.push(structured.to_string());
    }

    let mut text = clip_text_output(text_parts.join("\n\n"));
    if omitted_images > 0 {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!(
            "[{omitted_images} image(s) omitted: a result keeps at most {MAX_RESULT_IMAGES} images \
and {} MiB of image data. Request a smaller result (max_bytes, format jpeg, a window target) or \
pass screenshot_file_path.]",
            MAX_RESULT_IMAGE_BYTES >> 20
        ));
    }
    if result.is_error {
        if images.is_empty() {
            return Err(ComputerUseError::ToolFailed(if text.is_empty() {
                format!("{raw_name} failed")
            } else {
                text
            }));
        }
        // Some failures carry observation (set_value with verified false,
        // run_batch's screenshots). An error string cannot hold images, so
        // the failure is stated in the text and the images are kept, as
        // upstream keeps the content of an isError result.
        return Ok(ProxyResult {
            text: format!("{raw_name} reported an error (isError: true).\n\n{text}"),
            images,
            details: Some(json!({"tool": raw_name, "isError": true})),
        });
    }
    Ok(ProxyResult {
        text,
        images,
        details: Some(json!({"tool": raw_name})),
    })
}

fn clip_text_output(text: String) -> String {
    if text.len() <= MAX_TEXT_OUTPUT_BYTES {
        return text;
    }
    let original_len = text.len();
    let end = truncate_utf8(&text, MAX_TEXT_OUTPUT_BYTES).len();
    format!(
        "{}\n\n[Output truncated: showing the first {} of {} bytes]",
        &text[..end],
        end,
        original_len
    )
}

/// Converts a transport error into guidance suitable for a model-facing tool.
///
/// A tool call that ended without a reply may or may not have acted, so the
/// model is told it was not replayed and to re-observe, as upstream's client
/// words it (`handleRequestFailure` in `mcp-client.ts`).
pub fn describe_session_error(error: &ComputerUseError) -> String {
    match error {
        ComputerUseError::Timeout { operation, .. } if operation == "tools/call" => format!(
            "{error}. {NOT_REPLAYED} Set {TIMEOUT_ENV_VAR} (milliseconds) for longer calls."
        ),
        ComputerUseError::Disconnected { operation, .. } if operation == "tools/call" => {
            format!("{error}. {NOT_REPLAYED}")
        }
        ComputerUseError::Cancelled => format!("{error}. {NOT_REPLAYED}"),
        ComputerUseError::Timeout { .. } | ComputerUseError::Disconnected { .. } => {
            format!("{error}. Run 'computer-use-linux doctor' to check desktop readiness.")
        }
        _ => error.to_string(),
    }
}

struct AgentCancellation<'a>(&'a crate::agent::CancellationToken);

impl Cancellation for AgentCancellation<'_> {
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Builds the current agent runtime's sequential `mcp` tool.
///
/// This is an adapter only; the caller remains responsible for adding the
/// returned tool to `agent::InitialState.tools` and for retaining or closing
/// the session as appropriate.
pub fn agent_tool(session: McpSession) -> crate::agent::Tool {
    let proxy = ComputerUseTool::new(session);
    let mut tool = crate::agent::Tool::new(
        "mcp",
        "Desktop MCP",
        TOOL_DESCRIPTION,
        proxy_parameters(),
        move |cancellation, _tool_call_id, arguments, on_update| {
            let parameters = Value::Object(arguments.into_iter().collect());
            let agent_cancellation = AgentCancellation(&cancellation);
            let update = |message| on_update(crate::agent::ToolResult::text(message));
            let result = proxy
                .execute_with(&parameters, &agent_cancellation, Some(&update))
                .map_err(|error| describe_session_error(&error))?;
            let content = result.llm_content();
            Ok(crate::agent::ToolResult {
                content,
                details: result.details,
                ..crate::agent::ToolResult::default()
            })
        },
    );
    tool.execution_mode = Some(crate::agent::ToolExecutionMode::Sequential);
    tool
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Cursor,
        process,
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
    };

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    const HELPER_ENV: &str = "GOSHCODER_COMPUTERUSE_TEST_HELPER";

    fn test_dir(label: &str) -> PathBuf {
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "goshcoder-computeruse-{label}-{}-{sequence}",
            process::id()
        ))
    }

    fn executable(path: &Path) {
        fs::create_dir_all(path.parent().expect("test path parent"))
            .expect("create test directory");
        fs::write(path, b"#!/bin/sh\n").expect("write executable");
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make executable");
    }

    /// A relative spelling of `absolute`, resolved from the current
    /// directory, so a test can name a temporary file relatively without
    /// writing anything under the working tree.
    fn relative_from_cwd(absolute: &Path) -> PathBuf {
        let cwd = env::current_dir().expect("current directory");
        let depth = cwd.components().count().saturating_sub(1);
        let relative = PathBuf::from("../".repeat(depth))
            .join(absolute.strip_prefix("/").expect("absolute test path"));
        assert!(relative.is_relative());
        assert!(
            fs::metadata(&relative).is_ok(),
            "relative path must resolve"
        );
        relative
    }

    #[test]
    fn binary_discovery_prefers_override_then_path_then_local_bin() {
        let root = test_dir("discovery");
        let override_path = root.join("override");
        let path_dir = root.join("path");
        let home = root.join("home");
        executable(&override_path);
        executable(&path_dir.join(SERVER_NAME));
        executable(&home.join(".local/bin").join(SERVER_NAME));

        let values = BTreeMap::from([
            (BINARY_ENV_VAR.to_owned(), OsString::from(&override_path)),
            (
                "PATH".to_owned(),
                env::join_paths([&path_dir]).expect("PATH"),
            ),
            ("HOME".to_owned(), OsString::from(&home)),
        ]);
        assert_eq!(
            find_binary_from(|name| values.get(name).cloned()),
            Some(override_path.clone())
        );

        fs::remove_file(&override_path).expect("remove override");
        assert_eq!(
            find_binary_from(|name| values.get(name).cloned()),
            Some(path_dir.join(SERVER_NAME))
        );

        fs::remove_file(path_dir.join(SERVER_NAME)).expect("remove PATH binary");
        assert_eq!(
            find_binary_from(|name| values.get(name).cloned()),
            Some(home.join(".local/bin").join(SERVER_NAME))
        );
        fs::remove_dir_all(root).expect("clean test directory");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_rejects_non_executable_files_even_as_the_override() {
        let root = test_dir("permissions");
        fs::create_dir_all(&root).expect("create test directory");
        let candidate = root.join(SERVER_NAME);
        fs::write(&candidate, b"not executable").expect("write candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o644))
            .expect("remove executable bit");

        let path_values =
            BTreeMap::from([("PATH".to_owned(), env::join_paths([&root]).expect("PATH"))]);
        assert_eq!(
            find_binary_from(|name| path_values.get(name).cloned()),
            None
        );

        let override_values =
            BTreeMap::from([(BINARY_ENV_VAR.to_owned(), OsString::from(&candidate))]);
        assert_eq!(
            find_binary_from(|name| override_values.get(name).cloned()),
            None,
            "a non-executable override is ignored, as upstream ignores it"
        );

        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755))
            .expect("restore executable bit");
        assert_eq!(
            find_binary_from(|name| override_values.get(name).cloned()),
            Some(candidate)
        );
        fs::remove_dir_all(root).expect("clean test directory");
    }

    // Unix path rules (`/` roots, `:` separators): computer-use-linux runs
    // only on Linux, and Windows spells both differently.
    #[cfg(unix)]
    #[test]
    fn discovery_ignores_relative_path_entries_and_overrides() {
        let root = test_dir("relative");
        let planted = root.join("planted");
        let trusted = root.join("trusted");
        executable(&planted.join(SERVER_NAME));
        executable(&trusted.join(SERVER_NAME));
        let relative_dir = relative_from_cwd(&planted);

        let values = BTreeMap::from([
            (
                "PATH".to_owned(),
                env::join_paths([&relative_dir, &trusted]).expect("PATH"),
            ),
            (
                BINARY_ENV_VAR.to_owned(),
                OsString::from(relative_dir.join(SERVER_NAME)),
            ),
        ]);
        assert_eq!(
            find_binary_from(|name| values.get(name).cloned()),
            Some(trusted.join(SERVER_NAME)),
            "a relative override and PATH entry resolve from the project directory"
        );

        let only_relative = BTreeMap::from([(
            "PATH".to_owned(),
            env::join_paths([&relative_dir]).expect("PATH"),
        )]);
        assert_eq!(
            find_binary_from(|name| only_relative.get(name).cloned()),
            None
        );

        // Control: the same directory spelled absolutely is found.
        let absolute = BTreeMap::from([(
            "PATH".to_owned(),
            env::join_paths([&planted]).expect("PATH"),
        )]);
        assert_eq!(
            find_binary_from(|name| absolute.get(name).cloned()),
            Some(planted.join(SERVER_NAME))
        );
        fs::remove_dir_all(root).expect("clean test directory");
    }

    #[cfg(unix)]
    #[test]
    fn legacy_registration_is_detected_without_touching_the_file() {
        let root = test_dir("legacy");
        let real = root.join("dotfiles").join("mcp.json");
        fs::create_dir_all(real.parent().expect("parent")).expect("create dotfiles directory");
        let contents = b"{ \"mcpServers\" : { \"computer-use-linux\" : {\"command\": \"/x\", \"args\": [\"mcp\"]} } }";
        fs::write(&real, contents).expect("seed config");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).expect("set mode");
        let link = root.join("mcp.json");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        assert!(has_legacy_registration(&link));
        assert_eq!(fs::read(&real).expect("read config"), contents);
        assert_eq!(
            fs::metadata(&real).expect("metadata").permissions().mode() & 0o777,
            0o644
        );
        assert!(
            fs::symlink_metadata(&link)
                .expect("link metadata")
                .file_type()
                .is_symlink()
        );

        for (name, contents) in [
            ("other.json", br#"{"mcpServers": {"other": {}}}"#.as_slice()),
            ("broken.json", b"{not json".as_slice()),
            ("array.json", b"[]".as_slice()),
            (
                "string.json",
                br#"{"mcpServers": {"computer-use-linux": "x"}}"#.as_slice(),
            ),
        ] {
            let path = root.join(name);
            fs::write(&path, contents).expect("write config");
            assert!(!has_legacy_registration(&path), "{name}");
            assert_eq!(fs::read(&path).expect("read config"), contents);
        }
        assert!(!has_legacy_registration(root.join("missing.json")));
        fs::remove_dir_all(root).expect("clean test directory");
    }

    // Unix path rules (`/` roots, `:` separators): computer-use-linux runs
    // only on Linux, and Windows spells both differently.
    #[cfg(unix)]
    #[test]
    fn forwarded_environment_keeps_only_desktop_variables_and_absolute_path_entries() {
        let variables = [
            ("ANTHROPIC_API_KEY", "secret"),
            ("GOSHCODER_AGENT_DIR", "/home/u/.goshcoder"),
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("LC_ALL", "C.UTF-8"),
            ("COMPUTER_USE_LINUX_ENABLE_REPL", "1"),
            ("PATH", "bin:/usr/bin::.:/opt/tools"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let forwarded = forwarded_environment(variables);
        let names = forwarded
            .keys()
            .map(|name| name.to_str().expect("utf-8 name"))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "COMPUTER_USE_LINUX_ENABLE_REPL",
                "DISPLAY",
                "LC_ALL",
                "PATH",
                "WAYLAND_DISPLAY"
            ]
        );
        assert_eq!(forwarded[OsStr::new("PATH")], "/usr/bin:/opt/tools");

        let no_absolute = forwarded_environment([(OsString::from("PATH"), OsString::from("bin"))]);
        assert_eq!(no_absolute[OsStr::new("PATH")], SAFE_CHILD_PATH);
        assert_eq!(
            forwarded_environment(std::iter::empty())[OsStr::new("PATH")],
            SAFE_CHILD_PATH
        );
    }

    #[test]
    fn timeouts_come_from_the_environment_only_when_valid() {
        let defaults = SessionTimeouts::default();
        assert_eq!(defaults.initialization, Duration::from_secs(60));
        assert_eq!(
            SessionTimeouts::from_env_value(Some(OsStr::new(" 1500 "))),
            SessionTimeouts {
                initialization: Duration::from_millis(1500),
                call: Duration::from_millis(1500),
            }
        );
        for invalid in ["", "abc", "0", "-5", "inf", "NaN", "1e400", "1e300"] {
            assert_eq!(
                SessionTimeouts::from_env_value(Some(OsStr::new(invalid))),
                defaults,
                "{invalid:?}"
            );
        }
        assert_eq!(SessionTimeouts::from_env_value(None), defaults);
    }

    #[test]
    fn names_schema_and_parameter_parser_cover_documented_shapes() {
        assert_eq!(prefixed_tool_name("doctor"), "computer_use_linux_doctor");
        assert_eq!(raw_tool_name("computer_use_linux_doctor"), "doctor");
        assert_eq!(raw_tool_name("doctor"), "doctor");

        let schema = json!({
            "type": "object",
            "properties": {
                "window_id": {"type": "string", "description": "Target window"},
                "max_width": {"type": "number"}
            },
            "required": ["window_id"]
        });
        let rendered = format_input_schema(&schema);
        assert!(rendered.contains("window_id (string, required): Target window"));
        assert!(rendered.contains("max_width (number, optional)"));

        assert_eq!(
            parse_proxy_request(&json!({"tool": "doctor", "args": {"verbose": true}}))
                .expect("call request"),
            ProxyRequest::Call {
                tool: "doctor".to_owned(),
                arguments: Map::from_iter([("verbose".to_owned(), Value::Bool(true))]),
            }
        );
        assert_eq!(
            parse_proxy_request(&json!({"search": "windows"})).expect("search request"),
            ProxyRequest::Search("windows".to_owned())
        );
        assert_eq!(
            parse_proxy_request(&json!({"server": SERVER_NAME})).expect("list request"),
            ProxyRequest::List {
                server: SERVER_NAME.to_owned()
            }
        );
        assert!(matches!(
            parse_proxy_request(&json!({"tool": "doctor", "args": []})),
            Err(ComputerUseError::InvalidInput(_))
        ));
    }

    /// Property shapes as the 0.7.67 server's schemars output has them.
    #[test]
    fn schema_rendering_resolves_nullable_types_references_and_enumerations() {
        let schema = json!({
            "$defs": {
                "ScreenshotOutputFormat": {"type": "string", "enum": ["png", "jpeg"]},
                "NodeDetail": {"oneOf": [
                    {"const": "minimal", "description": "smallest"},
                    {"const": "compact"},
                    {"const": "full"}
                ]},
                "ClickCoordinateSpace": {"type": "string", "enum": ["capture", "atspi"]},
                "BatchStep": {"type": "object", "properties": {}}
            },
            "type": "object",
            "properties": {
                "max_bytes": {"type": ["integer", "null"], "minimum": 0, "default": null,
                              "description": "Maximum bytes\nbefore base64."},
                "format": {"anyOf": [{"$ref": "#/$defs/ScreenshotOutputFormat"}, {"type": "null"}]},
                "tree_detail": {"anyOf": [{"$ref": "#/$defs/NodeDetail"}, {"type": "null"}]},
                "coordinate_space": {"$ref": "#/$defs/ClickCoordinateSpace", "default": "capture"},
                "states": {"type": "array", "items": {"type": "string"}, "default": []},
                "steps": {"type": "array", "items": {"$ref": "#/$defs/BatchStep"}},
                "args": {"description": "Anything"},
                "dangling": {"$ref": "#/$defs/Missing"}
            },
            "required": ["steps"]
        });
        let rendered = format_input_schema(&schema);
        for expected in [
            "- max_bytes (integer, optional): Maximum bytes before base64.",
            "- format (png | jpeg, optional)",
            "- tree_detail (minimal | compact | full, optional)",
            "- coordinate_space (capture | atspi, optional, default capture)",
            "- states (array of string, optional, default [])",
            "- steps (array of object, required)",
            "- args (any, optional): Anything",
            "- dangling (any, optional)",
        ] {
            assert!(
                rendered.lines().any(|line| line == expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
    }

    fn named_tool(name: &str, description: &str) -> McpTool {
        McpTool {
            name: name.to_owned(),
            description: description.to_owned(),
            ..McpTool::default()
        }
    }

    #[test]
    fn search_scores_words_names_aliases_and_descriptions() {
        let mut tools = vec![
            named_tool("doctor", "Readiness report"),
            named_tool("type_text", "Type literal text using keyboard input"),
            named_tool(
                "press_key",
                "Press a key or key-combination on the keyboard",
            ),
            named_tool("list_windows", "List desktop windows"),
            named_tool("focused_window", "Report the focused window"),
            named_tool("screenshot", "Capture the screen"),
        ];
        let names = |query: &str, tools: &[McpTool]| {
            search_matches(tools, query)
                .into_iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("type text", &tools)[0], "type_text");
        assert_eq!(names("keyboard shortcut", &tools)[0], "press_key");
        assert_eq!(names("computer_use_linux_doctor", &tools), ["doctor"]);
        assert_eq!(names("screen capture", &tools)[0], "screenshot");
        assert!(names("quantum entanglement", &tools).is_empty());

        for index in 0..10 {
            tools.push(named_tool(&format!("window_tool_{index}"), "window"));
        }
        assert_eq!(names("window", &tools).len(), MAX_SEARCH_RESULTS);
    }

    #[test]
    fn tool_description_carries_the_current_upstream_procedure() {
        assert!(!TOOL_DESCRIPTION.contains("Start with doctor"));
        for expected in [
            "Begin each desktop turn with get_app_state",
            "snapshot_id",
            "doctor only for the full report",
            "screenshot_after",
            "not replayed",
        ] {
            assert!(TOOL_DESCRIPTION.contains(expected), "{expected}");
        }
    }

    #[test]
    fn bounded_reader_rejects_oversized_and_unterminated_frames() {
        let mut oversized = BufReader::new(Cursor::new(b"12345\n".to_vec()));
        assert!(read_bounded_line(&mut oversized, 4).is_err());

        let mut unterminated = BufReader::new(Cursor::new(b"{}".to_vec()));
        assert!(matches!(
            read_bounded_line(&mut unterminated, 10),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn only_undecodable_stdout_lines_count_toward_the_skip_limit() {
        let mut noisy = Vec::new();
        for index in 0..(MAX_SKIPPED_MESSAGES + 8) {
            let notification = json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": index}
            });
            noisy.extend_from_slice(notification.to_string().as_bytes());
            noisy.push(b'\n');
        }
        let unrelated = json!({"jsonrpc": "2.0", "id": 41, "result": {"other": true}});
        noisy.extend_from_slice(unrelated.to_string().as_bytes());
        noisy.push(b'\n');
        let reply = json!({"jsonrpc": "2.0", "id": 42, "result": {"ok": true}});
        noisy.extend_from_slice(reply.to_string().as_bytes());
        noisy.push(b'\n');
        let mut reader = BufReader::new(Cursor::new(noisy));
        let first = read_response_frame(&mut reader)
            .expect("frame after many notifications")
            .expect("a response");
        assert_eq!(first.get("id"), Some(&json!(41)));
        let second = read_response_frame(&mut reader)
            .expect("second frame")
            .expect("a response");
        assert_eq!(
            decode_response(second).expect("decode"),
            json!({"ok": true})
        );
        assert!(read_response_frame(&mut reader).expect("eof").is_none());

        let mut garbage = Vec::new();
        for _ in 0..=MAX_SKIPPED_MESSAGES {
            garbage.extend_from_slice(b"not json\n");
        }
        garbage.extend_from_slice(reply.to_string().as_bytes());
        garbage.push(b'\n');
        let mut reader = BufReader::new(Cursor::new(garbage));
        assert!(matches!(
            read_response_frame(&mut reader),
            Err(ComputerUseError::Protocol(message)) if message.contains("malformed")
        ));
    }

    fn image_item(data: String, mime_type: &str) -> McpContentItem {
        McpContentItem {
            kind: "image".to_owned(),
            text: None,
            data: Some(data),
            mime_type: Some(mime_type.to_owned()),
        }
    }

    fn text_item(text: &str) -> McpContentItem {
        McpContentItem {
            kind: "text".to_owned(),
            text: Some(text.to_owned()),
            ..McpContentItem::default()
        }
    }

    #[test]
    fn image_content_requires_an_image_mime_type_and_bounded_data() {
        let result_with = |data: String, mime_type: &str| McpCallResult {
            content: vec![image_item(data, mime_type)],
            ..McpCallResult::default()
        };

        let accepted =
            call_result_to_proxy_result("screenshot", result_with("cG5n".to_owned(), "IMAGE/png"))
                .expect("an image payload of any mime case is accepted");
        assert_eq!(accepted.images.len(), 1);

        let error =
            call_result_to_proxy_result("screenshot", result_with("cG5n".to_owned(), "text/html"))
                .expect_err("non-image content must not become an image block");
        assert!(
            matches!(&error, ComputerUseError::Protocol(message) if message.contains("mimeType \"text/html\"")),
            "unexpected error: {error}"
        );

        // About 3 MiB decoded: over the per-result budget, so it is dropped
        // with a notice rather than failing the call.
        let oversized = "A".repeat(4 << 20);
        let result = call_result_to_proxy_result("screenshot", result_with(oversized, "image/png"))
            .expect("an oversized image is dropped, not fatal");
        assert!(result.images.is_empty());
        assert!(
            result.text.contains("1 image(s) omitted"),
            "{}",
            result.text
        );
    }

    #[test]
    fn result_conversion_caps_images_keeps_error_observation_and_falls_back_to_structure() {
        let small = || image_item("cG5n".to_owned(), "image/png");
        let five = McpCallResult {
            content: vec![
                text_item("caption"),
                small(),
                small(),
                small(),
                small(),
                small(),
            ],
            ..McpCallResult::default()
        };
        let capped = call_result_to_proxy_result("run_batch", five).expect("capped");
        assert_eq!(capped.images.len(), MAX_RESULT_IMAGES);
        assert!(capped.text.starts_with("caption"));
        assert!(capped.text.contains("1 image(s) omitted"));

        let failed_with_image = McpCallResult {
            content: vec![text_item("{\"ok\":false,\"verified\":false}"), small()],
            is_error: true,
            ..McpCallResult::default()
        };
        let kept = call_result_to_proxy_result("set_value", failed_with_image)
            .expect("an error with observation keeps its image");
        assert_eq!(kept.images.len(), 1);
        assert!(kept.text.contains("isError: true"));
        assert!(kept.text.contains("\"verified\":false"));
        assert_eq!(
            kept.details,
            Some(json!({"tool": "set_value", "isError": true}))
        );

        // Control: an error without images stays an error.
        let failed = McpCallResult {
            content: vec![text_item("no such element")],
            is_error: true,
            ..McpCallResult::default()
        };
        assert!(matches!(
            call_result_to_proxy_result("click", failed),
            Err(ComputerUseError::ToolFailed(message)) if message == "no such element"
        ));

        let structured_only = McpCallResult {
            structured_content: Some(json!({"ok": true, "windows": []})),
            ..McpCallResult::default()
        };
        let rendered =
            call_result_to_proxy_result("list_windows", structured_only).expect("structured");
        assert_eq!(rendered.text, "{\"ok\":true,\"windows\":[]}");

        // Control: text, when present, is not duplicated by the structure.
        let both = McpCallResult {
            content: vec![text_item("{\"ok\":true}")],
            structured_content: Some(json!({"ok": true})),
            ..McpCallResult::default()
        };
        assert_eq!(
            call_result_to_proxy_result("doctor", both)
                .expect("text")
                .text,
            "{\"ok\":true}"
        );
    }

    #[test]
    fn session_errors_tell_the_model_what_was_not_replayed() {
        let timeout = ComputerUseError::Timeout {
            operation: "tools/call".to_owned(),
            stderr: Some("portal busy".to_owned()),
        };
        let described = describe_session_error(&timeout);
        assert!(described.contains("server stderr: portal busy"));
        assert!(described.contains("not replayed"));
        assert!(described.contains(TIMEOUT_ENV_VAR));
        assert!(describe_session_error(&ComputerUseError::Cancelled).contains("not replayed"));

        let startup = ComputerUseError::Timeout {
            operation: "initialize".to_owned(),
            stderr: None,
        };
        let described = describe_session_error(&startup);
        assert!(described.contains("computer-use-linux doctor"));
        assert!(!described.contains("not replayed"));
        assert_eq!(
            describe_session_error(&ComputerUseError::ToolFailed("nope".to_owned())),
            "nope"
        );
    }

    fn helper_session() -> McpSession {
        let command = ServerCommand::new(
            env::current_exe().expect("current test executable"),
            [
                OsString::from("--exact"),
                OsString::from("computeruse::tests::helper_mcp_server"),
                OsString::from("--nocapture"),
            ],
        )
        .with_env(HELPER_ENV, "1");
        McpSession::from_command(command).with_timeouts(SessionTimeouts {
            initialization: Duration::from_secs(5),
            call: Duration::from_secs(5),
        })
    }

    fn call_text(session: &McpSession, name: &str) -> String {
        session
            .call(name, Map::new())
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .content
            .into_iter()
            .find_map(|item| item.text)
            .unwrap_or_default()
    }

    fn write_rpc_line(value: Value) {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        serde_json::to_writer(&mut writer, &value).expect("encode helper response");
        writer.write_all(b"\n").expect("delimiter");
        writer.flush().expect("flush helper response");
    }

    fn reply(id: &Value, result: Value) {
        write_rpc_line(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn text_result(text: impl Into<String>) -> Value {
        json!({"content": [{"type": "text", "text": text.into()}]})
    }

    /// Runs only in a re-executed test process and behaves like a small,
    /// deliberately noisy newline-delimited MCP server. Slow tools answer
    /// from their own threads so a cancelled call can outlive later ones.
    #[test]
    fn helper_mcp_server() {
        if env::var_os(HELPER_ENV).is_none() {
            return;
        }
        let cancelled = Mutex::new(Vec::<Value>::new());
        let ignore_eof = AtomicBool::new(false);
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        let mut line = String::new();

        loop {
            line.clear();
            if reader.read_line(&mut line).expect("read helper request") == 0 {
                if ignore_eof.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_secs(30));
                }
                return;
            }
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = request.get("id").cloned();
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    let id = id.expect("initialize id");
                    let unrelated = id.as_u64().unwrap_or_default().saturating_add(10_000);
                    reply(&Value::from(unrelated), json!({"ignored": true}));
                    write_rpc_line(json!({"jsonrpc": "2.0", "method": "notifications/progress"}));
                    let client = &params["clientInfo"];
                    let instructions = format!(
                        "Begin with get_app_state. client={}/{} title={} protocol={}",
                        client["name"].as_str().unwrap_or_default(),
                        client["version"].as_str().unwrap_or_default(),
                        client["title"].as_str().unwrap_or_default(),
                        params["protocolVersion"].as_str().unwrap_or_default(),
                    );
                    reply(
                        &id,
                        json!({
                            "protocolVersion": params["protocolVersion"],
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "fake-computer-use", "version": "0"},
                            "instructions": instructions
                        }),
                    );
                }
                "notifications/initialized" => {
                    write_rpc_line(json!({"jsonrpc": "2.0", "method": "notifications/progress"}));
                }
                "notifications/cancelled" => {
                    lock(&cancelled).push(params["requestId"].clone());
                }
                "tools/list" => {
                    let id = id.expect("tools/list id");
                    reply(
                        &id,
                        json!({
                            "tools": [
                                {
                                    "name": "doctor",
                                    "description": "Readiness report",
                                    "annotations": {"readOnlyHint": true},
                                    "inputSchema": {"type": "object", "properties": {}}
                                },
                                {
                                    "name": "screenshot",
                                    "description": "Capture the screen as a bounded image"
                                },
                                {
                                    "name": "click",
                                    "description": "Click an element",
                                    "annotations": {
                                        "readOnlyHint": false,
                                        "destructiveHint": true
                                    }
                                },
                                {
                                    "name": "wait",
                                    "description": "Wait briefly for serialization testing"
                                }
                            ]
                        }),
                    );
                }
                "tools/call" => {
                    let id = id.expect("tools/call id");
                    let name = params["name"].as_str().unwrap_or_default().to_owned();
                    let result = match name.as_str() {
                        "doctor" => text_result("{\"readiness\":{\"blockers\":[]}}"),
                        "screenshot" => json!({
                            "content": [
                                {"type": "text", "text": "{\"coordinate_width\":1920,\"scale\":1}"},
                                {"type": "image", "data": "cG5nLWJ5dGVz", "mimeType": "image/png"}
                            ]
                        }),
                        "click" => json!({
                            "isError": true,
                            "content": [{"type": "text", "text": "no such element"}]
                        }),
                        "pid" => text_result(process::id().to_string()),
                        "cancelled" => {
                            text_result(Value::from(lock(&cancelled).clone()).to_string())
                        }
                        "env" => text_result(
                            Value::from(
                                env::vars_os()
                                    .map(|(name, _)| name.to_string_lossy().into_owned())
                                    .collect::<Vec<_>>(),
                            )
                            .to_string(),
                        ),
                        "ignore_eof" => {
                            ignore_eof.store(true, Ordering::SeqCst);
                            text_result("armed")
                        }
                        "stderr_exit" => {
                            let _ = io::stderr().write_all(b"boom: helper failed\n");
                            let _ = io::stderr().flush();
                            process::exit(3);
                        }
                        "wait" | "hang" => {
                            let millis = params["arguments"]["ms"]
                                .as_u64()
                                .unwrap_or(if name == "wait" { 100 } else { 500 });
                            let finished = text_result(format!("{name} finished"));
                            let id = id.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(millis));
                                reply(&id, finished);
                            });
                            continue;
                        }
                        _ => json!({"content": []}),
                    };
                    reply(&id, result);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn stdio_session_initializes_matches_ids_and_decodes_calls() {
        let session = helper_session();
        let tools = session.tools().expect("tools");
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0].name, "doctor");
        assert_eq!(
            tools[0].annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        assert_eq!(session.tools().expect("cached tools").len(), 4);

        let instructions = session.instructions().expect("server instructions");
        assert!(
            instructions.contains(&format!(
                "client=goshcoder/{} title=GoshCoder",
                env!("CARGO_PKG_VERSION")
            )),
            "{instructions}"
        );
        assert!(
            instructions.contains("protocol=2025-11-25"),
            "{instructions}"
        );

        let result = session.call("doctor", Map::new()).expect("doctor");
        assert!(
            result.content[0]
                .text
                .as_deref()
                .is_some_and(|text| text.contains("readiness"))
        );
        session.close();
        assert!(session.instructions().is_none());
    }

    #[test]
    fn timeout_abandons_the_request_and_keeps_the_process() {
        let session = helper_session().with_timeouts(SessionTimeouts {
            initialization: Duration::from_secs(5),
            call: Duration::from_millis(500),
        });
        let pid = call_text(&session, "pid");
        let arguments = Map::from_iter([("ms".to_owned(), json!(1500))]);
        assert!(matches!(
            session.call("hang", arguments),
            Err(ComputerUseError::Timeout { operation, .. }) if operation == "tools/call"
        ));
        // Let the abandoned reply arrive; the next call must skip it.
        thread::sleep(Duration::from_millis(1300));
        assert!(call_text(&session, "doctor").contains("readiness"));
        assert_eq!(call_text(&session, "pid"), pid, "the process survives");
        let cancelled: Vec<Value> =
            serde_json::from_str(&call_text(&session, "cancelled")).expect("cancelled ids");
        assert_eq!(cancelled.len(), 1, "the server is told to cancel the call");
        session.close();
    }

    struct CancelAfter(Instant);

    impl Cancellation for CancelAfter {
        fn is_cancelled(&self) -> bool {
            Instant::now() >= self.0
        }
    }

    #[test]
    fn cancellation_notifies_the_server_and_keeps_the_process() {
        let session = helper_session();
        let pid = call_text(&session, "pid");
        let cancel = CancelAfter(Instant::now() + Duration::from_millis(150));
        let arguments = Map::from_iter([("ms".to_owned(), json!(1500))]);
        assert!(matches!(
            session.call_with(&cancel, "hang", arguments),
            Err(ComputerUseError::Cancelled)
        ));
        assert_eq!(call_text(&session, "pid"), pid);
        let cancelled: Vec<Value> =
            serde_json::from_str(&call_text(&session, "cancelled")).expect("cancelled ids");
        assert_eq!(cancelled.len(), 1);
        session.close();
    }

    #[test]
    fn server_exit_reports_its_stderr_and_restarts_lazily() {
        let session = helper_session();
        let error = session
            .call("stderr_exit", Map::new())
            .expect_err("the server exited mid-call");
        assert!(
            matches!(&error, ComputerUseError::Disconnected { operation, .. } if operation == "tools/call"),
            "{error:?}"
        );
        assert!(error.to_string().contains("boom: helper failed"), "{error}");
        assert!(describe_session_error(&error).contains("not replayed"));
        assert!(call_text(&session, "doctor").contains("readiness"));
        session.close();
    }

    #[test]
    fn server_environment_holds_only_forwarded_variables() {
        let session = helper_session();
        let names: Vec<String> =
            serde_json::from_str(&call_text(&session, "env")).expect("environment names");
        assert!(names.iter().any(|name| name == "PATH"));
        assert!(names.iter().any(|name| name == HELPER_ENV));
        for name in &names {
            // macOS adds `__CF_USER_TEXT_ENCODING` to every process that
            // loads CoreFoundation, whatever environment it was given.
            assert!(
                name == HELPER_ENV
                    || name.starts_with("LC_")
                    || (cfg!(target_os = "macos") && name == "__CF_USER_TEXT_ENCODING")
                    || FORWARDED_ENVIRONMENT.contains(&name.as_str()),
                "{name} leaked into the server environment"
            );
        }
        session.close();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn close_terminates_a_server_that_ignores_stdin_eof() {
        let session = helper_session();
        let pid = call_text(&session, "pid");
        assert_eq!(call_text(&session, "ignore_eof"), "armed");
        let started = Instant::now();
        session.close();
        assert!(
            started.elapsed() < TERMINATE_GRACE,
            "SIGTERM, not the SIGKILL fallback, should end it ({:?})",
            started.elapsed()
        );
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn proxy_lists_searches_calls_and_extracts_images() {
        let proxy = ComputerUseTool::new(helper_session());
        let listed = proxy
            .execute(&json!({"server": SERVER_NAME}))
            .expect("list tools");
        assert!(listed.text.starts_with("Server instructions from"));
        assert!(listed.text.contains("Begin with get_app_state."));
        assert!(
            listed
                .text
                .contains("`computer_use_linux_doctor` [read-only]")
        );
        assert!(
            listed
                .text
                .contains("`computer_use_linux_click` [destructive]")
        );

        let searched = proxy
            .execute(&json!({"search": "doctor"}))
            .expect("search tools");
        assert!(searched.text.contains("### computer_use_linux_doctor"));

        let screenshot = proxy
            .execute(&json!({"tool": "computer_use_linux_screenshot"}))
            .expect("screenshot");
        assert!(screenshot.text.contains("coordinate_width"));
        assert_eq!(
            screenshot.images,
            vec![ImageResult {
                data: "cG5nLWJ5dGVz".to_owned(),
                mime_type: "image/png".to_owned()
            }]
        );
        assert_eq!(screenshot.details, Some(json!({"tool": "screenshot"})));

        assert!(matches!(
            proxy.execute(&json!({"tool": "click", "args": {"x": 1}})),
            Err(ComputerUseError::ToolFailed(message)) if message.contains("no such element")
        ));
        let unknown = proxy
            .execute(&json!({"tool": "computer_use_linux_missing"}))
            .expect("unknown is guidance");
        assert!(unknown.text.contains("not found"));
    }

    #[test]
    fn session_serializes_stateful_calls_across_clones() {
        let session = helper_session();
        let first = session.clone();
        let second = session.clone();
        let started = Instant::now();
        let left = thread::spawn(move || first.call("wait", Map::new()).expect("first call"));
        let right = thread::spawn(move || second.call("wait", Map::new()).expect("second call"));
        left.join().expect("first thread");
        right.join().expect("second thread");
        assert!(
            started.elapsed() >= Duration::from_millis(180),
            "two 100ms calls should not overlap"
        );
        session.close();
    }

    #[test]
    fn agent_adapter_is_sequential_and_emits_llm_images() {
        let tool = agent_tool(helper_session());
        assert_eq!(
            tool.execution_mode,
            Some(crate::agent::ToolExecutionMode::Sequential)
        );
        let result = (tool.execute)(
            crate::agent::CancellationToken::default(),
            "call-id".to_owned(),
            BTreeMap::from([("tool".to_owned(), Value::String("screenshot".to_owned()))]),
            Arc::new(|_: crate::agent::ToolResult| {}),
        )
        .expect("agent screenshot");
        assert!(result.content.iter().any(|block| {
            matches!(
                block,
                crate::llm::ContentBlock::Image(image) if image.mime_type == "image/png"
            )
        }));
    }
}
