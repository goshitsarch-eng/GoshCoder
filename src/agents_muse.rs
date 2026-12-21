//! Muse Code as a driven agent ([`crate::agents`]).
//!
//! Meta documents two ways to run Muse Code from another program: `muse exec`
//! for one prompt, and a session protocol, served by `muse serve` on its
//! standard streams, for programs that want to hold a conversation, show
//! what the agent does and answer what it asks
//! (<https://dev.meta.ai/docs/muse-code>, "Drive it from your own program").
//! This is a client of the second, written against the wire declarations
//! Meta publishes in `@muse-code/sdk` 1.4.28 (MIT); none of that package is
//! bundled or run.
//!
//! The protocol is JSON-RPC 2.0, one message per line. GoshCoder identifies
//! itself as `goshcoder` in the handshake. One host process serves every
//! session of a GoshCoder process: the coding session and the advisor's are
//! separate sessions on it.
//!
//! What this client relies on, all from the stable surface:
//!
//! - `initialize` then the `initialized` notification;
//! - `session/start` (and `session/resume`), `session/compact`, `turn/start`,
//!   `turn/steer`, `turn/interrupt`, `model/list`, and `view/page`;
//! - the `item/started`, `item/updated`, `item/delta`, `item/completed`,
//!   `session/contextUsage`, `session/tokenUsage`, `session/modelChanged`, and
//!   `turn/completed` notifications;
//! - `approval/request` answered with `approval/decide`, and
//!   `userInput/request` answered with `userInput/answer` or
//!   `userInput/cancel`.
//!
//! Commands carry a client-minted UUIDv7 `commandId`, as the protocol asks.
//! Muse Code signs in by itself (`muse`, then `/login`); GoshCoder never
//! sees, stores or sends its credential.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::{
    agents::{
        self, AllowanceKind, AllowanceSlot, AllowanceSnapshot, AllowanceWindow, Answer, Ask,
        AskKind, Choice, ContextOccupancy, ContextUsage, Control, DEFAULT_ALLOWANCE_STALE_MS,
        Driver, Event, Failure, FailureKind, Finish, LiveContext, ModelIdentitySource, Outcome,
        Permissions, Question, Reply, ResolvedAgentIdentity, Role, Running, Session, SessionTokens,
        Spec, ToolEnd, ToolStart, bump_model_identity_revision, normalize_requested_model_key,
        now_epoch_ms, resolve_agent_model_identity,
    },
    llm,
};

pub const PROVIDER_ID: &str = "muse-code";
/// The prefix Muse Code's tool calls are recorded under.
pub const PREFIX: &str = "muse_";
/// Overrides where the `muse` program is looked for.
pub const BINARY_ENVIRONMENT: &str = "GOSHCODER_MUSE_BIN";
/// Muse Code bills this key, pay-as-you-go, in preference to its own
/// sign-in.
pub const API_KEY_ENVIRONMENT: &str = "META_API_KEY";
/// Muse Code's own permission profiles, by the ids it gives them: one that
/// can only read, and the one it calls Unrestricted (no approval and no
/// sandbox; what `muse --yolo` runs with).
const READ_ONLY_PROFILE: &str = ":read-only";
const UNRESTRICTED_PROFILE: &str = ":unrestricted";

const NAME: &str = "Muse Code";
/// How long a request that is only an acknowledgement may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Starting the host includes loading its settings and, on first use, its
/// own update check.
const START_TIMEOUT: Duration = Duration::from_secs(90);
const STDERR_TAIL: usize = 12;

const NOT_INSTALLED: &str = "Muse Code is not installed, or `muse` is not on PATH. Install it from https://dev.meta.ai/docs/muse-code, run `muse` once and sign in, then try again.";
const SIGNED_OUT: &str = "Muse Code is not signed in. Run `muse` in a terminal, sign in there (`/login`), and send the message again.";

// ---------------------------------------------------------------------------
// Finding the program

/// Where the `muse` program is: the override, else the first on `PATH`.
pub fn find_binary(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(explicit) = lookup(BINARY_ENVIRONMENT).filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(explicit.trim()));
    }
    agents::find_on_path("muse", &lookup)
}

// ---------------------------------------------------------------------------
// The wire

/// What the host and this client write to and read from. A child process in
/// production; a pair of pipes in tests.
pub struct Wire {
    pub input: Box<dyn Write + Send>,
    pub output: Box<dyn Read + Send>,
    pub errors: Option<Box<dyn Read + Send>>,
    pub child: Option<Child>,
}

/// Starts a host.
pub type Launcher = Arc<dyn Fn() -> Result<Wire, Failure> + Send + Sync>;

fn spawn_host(binary: &Path) -> Result<Wire, Failure> {
    let mut command = Command::new(binary);
    command
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::detach_console(&mut command);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new(FailureKind::NotInstalled, NOT_INSTALLED)
        } else {
            Failure::other(format!(
                "Muse Code could not be started ({}): {error}",
                binary.display()
            ))
        }
    })?;
    let input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    let errors = child.stderr.take().expect("piped stderr");
    Ok(Wire {
        input: Box::new(input),
        output: Box::new(output),
        errors: Some(Box::new(errors)),
        child: Some(child),
    })
}

struct RpcError {
    code: i64,
    reason: String,
    message: String,
}

/// The host's code for a request that needs a capability the connection
/// was not given.
const CAPABILITY_REQUIRED: i64 = -32010;

impl RpcError {
    /// Whether the host refused a session over the MCP servers it was to
    /// have: the capability for them was not given, or one has the name of
    /// a server set up in Muse Code itself.
    fn refuses_servers(&self) -> bool {
        self.code == CAPABILITY_REQUIRED
            || [&self.reason, &self.message].iter().any(|said| {
                let said = said.to_ascii_lowercase();
                said.contains("sessionmcp")
                    || said.contains("session_mcp")
                    || said.contains("capabilityrequired")
            })
    }
}

impl RpcError {
    fn failure(&self, doing: &str) -> Failure {
        let detail = if self.reason.is_empty() {
            self.message.clone()
        } else {
            format!("{} ({})", self.message, self.reason)
        };
        Failure::other(format!("Muse Code refused to {doing}: {detail}"))
    }
}

type Waiter = Sender<Result<Value, RpcError>>;

/// Verified runtime model identity & catalog display names observed from
/// Muse Code's `session/start`, `session/resume`, `session/modelChanged`, and `model/list`.
#[derive(Default)]
struct MuseRuntimeIdentity {
    by_requested: BTreeMap<String, String>,
    catalog_names: BTreeMap<String, String>,
    catalog_default: Option<String>,
}

impl MuseRuntimeIdentity {
    fn record_runtime(&mut self, requested_key: &str, model_id: &str) -> bool {
        let clean = model_id.trim();
        if clean.is_empty() || agents::is_generic_default_id(clean) {
            return false;
        }
        if self.by_requested.get(requested_key).map(String::as_str) == Some(clean) {
            return false;
        }
        self.by_requested
            .insert(requested_key.to_owned(), clean.to_owned());
        true
    }

    fn record_catalog(&mut self, listed: &Value) -> bool {
        let mut changed = false;
        if let Some(models) = listed.get("models").and_then(Value::as_array) {
            for model in models {
                let id = text(Some(model), "modelId");
                if id.is_empty() {
                    continue;
                }
                let display = [text(Some(model), "label"), text(Some(model), "displayName")]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or_default();
                if !display.is_empty()
                    && self.catalog_names.get(&id).map(String::as_str) != Some(display.as_str())
                {
                    self.catalog_names.insert(id.clone(), display);
                    changed = true;
                }
                if model.get("isDefault").and_then(Value::as_bool) == Some(true)
                    && self.catalog_default.as_deref() != Some(id.as_str())
                {
                    self.catalog_default = Some(id);
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Context limits reported by `model/list`, used as a fallback until live
/// `session/contextUsage` notifications report the session's effective window.
#[derive(Default)]
struct ModelLimits {
    limits: Mutex<BTreeMap<String, u64>>,
    default: AtomicU64,
}

impl ModelLimits {
    fn record(&self, listed: &Value) -> (BTreeMap<String, u64>, u64) {
        let mut limits = BTreeMap::new();
        let mut default = 0u64;
        if let Some(models) = listed.get("models").and_then(Value::as_array) {
            for model in models {
                let id = text(Some(model), "modelId");
                let limit = model
                    .get("contextLimit")
                    .and_then(Value::as_u64)
                    .filter(|&tokens| tokens > 0);
                if let Some(limit) = limit {
                    if !id.is_empty() {
                        limits.insert(id, limit);
                    }
                    if model.get("isDefault").and_then(Value::as_bool) == Some(true) {
                        default = limit;
                    }
                }
            }
        }
        *lock(&self.limits) = limits.clone();
        self.default.store(default, Ordering::Release);
        (limits, default)
    }

    fn get(&self, model_id: &str) -> Option<u64> {
        if !model_id.is_empty() {
            lock(&self.limits).get(model_id).copied()
        } else {
            let default = self.default.load(Ordering::Acquire);
            (default > 0).then_some(default)
        }
    }
}

/// One running `muse serve` and everything in flight on it.
struct Host {
    writer: Mutex<Box<dyn Write + Send>>,
    waiting: Mutex<BTreeMap<u64, Waiter>>,
    next_request: AtomicU64,
    sessions: Mutex<BTreeMap<String, Arc<Shared>>>,
    model_limits: Arc<ModelLimits>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<MuseRuntimeIdentity>>,
    alive: AtomicBool,
    /// Whether the connection began with the capability to give a session
    /// MCP servers of its own.
    session_mcp: AtomicBool,
    child: Mutex<Option<Child>>,
    stderr: Mutex<VecDeque<String>>,
    #[cfg(test)]
    reader_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Host {
    fn start(
        wire: Wire,
        allowance: Arc<AllowanceSlot>,
        runtime_identity: Arc<Mutex<MuseRuntimeIdentity>>,
    ) -> Arc<Self> {
        let host = Arc::new(Self {
            writer: Mutex::new(wire.input),
            waiting: Mutex::new(BTreeMap::new()),
            next_request: AtomicU64::new(1),
            sessions: Mutex::new(BTreeMap::new()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance,
            runtime_identity,
            alive: AtomicBool::new(true),
            session_mcp: AtomicBool::new(false),
            child: Mutex::new(wire.child),
            stderr: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            reader_handle: Mutex::new(None),
        });
        if let Some(errors) = wire.errors {
            let tail = Arc::clone(&host);
            thread::spawn(move || {
                for line in BufReader::new(errors).lines().map_while(Result::ok) {
                    let mut lines = lock(&tail.stderr);
                    if lines.len() >= STDERR_TAIL {
                        lines.pop_front();
                    }
                    lines.push_back(line);
                }
            });
        }
        let reader = Arc::clone(&host);
        let output = wire.output;
        let reader_join = thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    reader.receive(&message);
                }
            }
            reader.lost();
        });
        #[cfg(test)]
        {
            *lock(&host.reader_handle) = Some(reader_join);
        }
        #[cfg(not(test))]
        let _ = reader_join;
        host
    }

    #[cfg(test)]
    fn join_reader_for_test(&self) {
        if let Some(handle) = lock(&self.reader_handle).take() {
            handle
                .join()
                .expect("muse host reader thread exited cleanly");
        }
    }

    fn record_model_limits(&self, listed: &Value) {
        if lock(&self.runtime_identity).record_catalog(listed) {
            bump_model_identity_revision();
        }
        let (limits, default_limit) = self.model_limits.record(listed);
        let sessions = lock(&self.sessions).values().cloned().collect::<Vec<_>>();
        for shared in sessions {
            shared.seed_fallback_window(&limits, default_limit);
        }
    }

    fn write(&self, message: &Value) -> Result<(), Failure> {
        let mut line = message.to_string();
        line.push('\n');
        let mut writer = lock(&self.writer);
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| Failure::other(format!("Muse Code is not listening: {error}")))
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, Failure> {
        self.call(method, params, timeout)?
            .map_err(|error| error.failure(method))
    }

    /// Sends a request and waits for its answer: the outer error is the
    /// transport's, the inner one the host's.
    fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Result<Value, RpcError>, Failure> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.gone());
        }
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        lock(&self.waiting).insert(id, sender);
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        // Empty parameters are left out, never sent as null.
        if params.as_object().is_some_and(|object| !object.is_empty()) {
            message["params"] = params;
        }
        if let Err(failure) = self.write(&message) {
            lock(&self.waiting).remove(&id);
            return Err(failure);
        }
        match receiver.recv_timeout(timeout) {
            Ok(answer) => Ok(answer),
            Err(_) => {
                lock(&self.waiting).remove(&id);
                Err(if self.alive.load(Ordering::Acquire) {
                    Failure::protocol(format!(
                        "Muse Code did not answer `{method}` within {} seconds.",
                        timeout.as_secs()
                    ))
                } else {
                    self.gone()
                })
            }
        }
    }

    fn notify(&self, method: &str) -> Result<(), Failure> {
        self.write(&json!({"jsonrpc": "2.0", "method": method}))
    }

    fn gone(&self) -> Failure {
        let tail = lock(&self.stderr)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if tail.trim().is_empty() {
            Failure::other("Muse Code stopped running.")
        } else {
            Failure::other(format!(
                "Muse Code stopped running. Its last words:\n{tail}"
            ))
        }
    }

    /// The reader reached the end: nothing in flight will be answered.
    fn lost(&self) {
        self.alive.store(false, Ordering::Release);
        lock(&self.waiting).clear();
        let failure = self.gone();
        for shared in lock(&self.sessions).values() {
            shared.mark_closed(failure.clone());
            shared.emit(Event::Finished(Finish::failed(failure.clone())));
        }
    }

    fn receive(&self, message: &Value) {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id");
        match (method, id) {
            // An answer to one of ours.
            (None, Some(id)) => {
                let Some(waiter) = id.as_u64().and_then(|id| lock(&self.waiting).remove(&id))
                else {
                    return;
                };
                let answer = match message.get("error") {
                    Some(error) => Err(RpcError {
                        code: error
                            .get("code")
                            .and_then(Value::as_i64)
                            .unwrap_or_default(),
                        reason: text(error.get("data"), "reason"),
                        message: text(Some(error), "message"),
                    }),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = waiter.send(answer);
            }
            (Some(method), id) => {
                // A request of the host's is acknowledged at once: the
                // receipt says it was shown, the decision goes separately.
                if let Some(id) = id {
                    let _ = self.write(&json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                }
                let empty = Value::Null;
                let params = message.get("params").unwrap_or(&empty);
                if method == "usage/changed" {
                    if let Some(snapshot) = parse_muse_usage(params, now_epoch_ms()) {
                        self.allowance.set(snapshot);
                    }
                    return;
                }
                let session = text(Some(params), "sessionId");
                let shared = lock(&self.sessions).get(&session).cloned();
                if let Some(shared) = shared {
                    shared.notified(method, params);
                }
            }
            (None, None) => {}
        }
    }

    fn stop(&self) {
        self.alive.store(false, Ordering::Release);
        // Closing its input is how a host is asked to leave.
        // R26-P1-13: Swap and drop the previous writer strictly OUTSIDE `self.writer`!
        let prev_writer = std::mem::replace(&mut *lock(&self.writer), Box::new(std::io::sink()));
        drop(prev_writer);
        if let Some(mut child) = lock(&self.child).take() {
            thread::spawn(move || {
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

fn command_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn text(value: Option<&Value>, name: &str) -> String {
    value
        .and_then(|value| value.get(name))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// One session's view of the event stream

#[derive(Default)]
struct ItemState {
    kind: String,
    /// Characters of text (or reasoning) already passed on.
    streamed: usize,
    /// The reasoning part the last delta belonged to.
    part: String,
    announced: bool,
    finished: bool,
}

#[derive(Default)]
struct Fold {
    events: Option<Sender<Event>>,
    turn: String,
    items: BTreeMap<String, ItemState>,
    /// Whether an earlier message of this turn produced text, so the next
    /// one starts a new paragraph.
    spoke: bool,
    /// Open requests, by the approval or prompt they belong to.
    asks: BTreeMap<String, Vec<String>>,
    /// Whether what runs is a compaction that was asked for, which ends
    /// with its own item.
    compacting: bool,
    /// Per-completion counted-once usage from the latest `session/tokenUsage`
    /// notification in this turn (cleared on compaction).
    last_completion_usage: Option<llm::Usage>,
    /// Whether a compaction succeeded during this turn.
    compacted_in_turn: bool,
}

/// Live context accounting for one Muse Code session, kept in its own mutex
/// so UI frames can read it without locking [`Fold`] or [`agents::Live`].
#[derive(Default)]
struct MuseContext {
    occupancy: ContextOccupancy,
    /// Authoritative effective context-window size from `session/contextUsage`.
    live_window: Option<u64>,
    /// Fallback catalog context limit from `model/list`, used until
    /// `live_window` is observed.
    fallback_window: Option<u64>,
    /// Effective model id known for this session.
    model_id: String,
    /// Whether any live `session/contextUsage` or compaction notification has
    /// arrived; prevents async `view/page` hydration from overwriting fresher
    /// live state.
    live_seen: bool,
    /// Whether a live `session/contextUsage` notification updated occupancy
    /// during the current turn.
    observed_in_turn: bool,
    /// Whether a compaction item is currently in progress.
    compaction_in_progress: bool,
    /// Whether a `session/contextUsage` notification arrived while
    /// `compaction_in_progress` was true.
    post_compact_usage_seen: bool,
}

impl MuseContext {
    fn effective_window(&self) -> Option<u64> {
        self.live_window.or(self.fallback_window)
    }

    fn snapshot(&self) -> ContextUsage {
        ContextUsage {
            occupancy: self.occupancy,
            window: self.effective_window(),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CompactionOrigin {
    /// Initiated by GoshCoder via `/compact` (`session/compact`).
    GoshCoder,
    /// Automatic agent-side compaction by Muse Code.
    Automatic,
    /// Manual compaction initiated outside GoshCoder.
    ExternalManual,
}

struct Shared {
    session: String,
    requested_key: String,
    fold: Mutex<Fold>,
    context: Mutex<MuseContext>,
    model_limits: Arc<ModelLimits>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<MuseRuntimeIdentity>>,
    /// What the session left running in the background. It outlives a
    /// turn: such a call usually ends after the turn that started it.
    left: Mutex<Left>,
}

impl LiveContext for Shared {
    fn context(&self) -> ContextUsage {
        lock(&self.context).snapshot()
    }
}

/// Calls the agent moved to the background, and how they ended.
#[derive(Default)]
struct Left {
    /// The item of each call still running, by the item's id and, where
    /// Muse Code gave one, by the provider's call id: its end is reported
    /// under either.
    running: BTreeMap<String, String>,
    /// Ends reported while no turn was open to say them in.
    ended: Vec<ToolEnd>,
    /// The items of calls whose end has been passed on, most recent last:
    /// Muse Code may report an end twice (as an item of its own and on the
    /// call's), and a later turn knows nothing of an earlier turn's calls.
    done: Vec<String>,
    /// Set when the host exits or closes this session, so a background wait
    /// stops promptly instead of waiting out the full timeout.
    closed: Option<Failure>,
}

impl agents::BackgroundEnds for Shared {
    fn take(&self) -> Vec<ToolEnd> {
        std::mem::take(&mut lock(&self.left).ended)
    }

    fn closed(&self) -> Option<Failure> {
        lock(&self.left).closed.clone()
    }
}

impl Shared {
    fn seed_fallback_window(&self, limits: &BTreeMap<String, u64>, default_limit: u64) {
        let mut ctx = lock(&self.context);
        if ctx.live_window.is_some() || ctx.fallback_window.is_some() {
            return;
        }
        let fallback = if !ctx.model_id.is_empty() {
            limits.get(&ctx.model_id).copied()
        } else {
            (default_limit > 0).then_some(default_limit)
        };
        ctx.fallback_window = fallback;
    }

    /// Hydrates the latest durable occupancy and effective window from a
    /// backward `view/page` result on session resume, stopping occupancy
    /// lookup at any installed compaction boundary so pre-compaction counts
    /// are never restored.
    fn hydrate_from_page(&self, events: &[Value]) {
        let mut saw_compaction = false;
        let mut occupancy = None;
        let mut window = None;
        let mut window_cleared = false;
        for event in events.iter().rev() {
            let method = text(Some(event), "method");
            let params = event.get("params").unwrap_or(&Value::Null);
            match method.as_str() {
                "session/contextUsage" => {
                    let (used, win) = context_usage_fields(params);
                    if window.is_none() && !window_cleared {
                        if let Some(win) = win {
                            window = Some(win);
                        } else if has_context_pressure(params) {
                            window_cleared = true;
                        }
                    }
                    if occupancy.is_none()
                        && !saw_compaction
                        && let Some(used) = used
                    {
                        occupancy = Some(ContextOccupancy::Measured(used));
                    }
                }
                "item/completed" => {
                    let item = params.get("item");
                    if text(item, "kind") == "compaction" {
                        let outcome = text(item, "outcome");
                        if !matches!(outcome.as_str(), "failed" | "cancelled" | "noop") {
                            if occupancy.is_none() {
                                occupancy = Some(
                                    item.and_then(|item| item.get("tokensAfter"))
                                        .and_then(Value::as_u64)
                                        .map_or(
                                            ContextOccupancy::UnknownAfterCompaction,
                                            ContextOccupancy::Measured,
                                        ),
                                );
                            }
                            saw_compaction = true;
                        }
                    }
                }
                "session/modelChanged" if window.is_none() => {
                    window_cleared = true;
                }
                _ => {}
            }
            if occupancy.is_some() && (window.is_some() || window_cleared) {
                break;
            }
        }
        if occupancy.is_none() && window.is_none() {
            return;
        }
        let (changed_window, snapshot) = {
            let mut ctx = lock(&self.context);
            if ctx.live_seen {
                return;
            }
            let prev_window = ctx.effective_window();
            if let Some(occ) = occupancy {
                ctx.occupancy = occ;
            }
            if let Some(win) = window {
                ctx.live_window = Some(win);
            }
            let now_window = ctx.effective_window();
            (
                now_window.filter(|&w| Some(w) != prev_window),
                ctx.snapshot(),
            )
        };
        if let Some(window) = changed_window {
            self.emit(Event::Window(window));
        }
        self.emit(Event::Context(snapshot));
    }

    fn context_usage_notified(&self, params: &Value) {
        let (used, window) = context_usage_fields(params);
        let has_pressure = has_context_pressure(params);
        if used.is_none() && window.is_none() && !has_pressure {
            return;
        }
        let (changed_window, snapshot) = {
            let mut ctx = lock(&self.context);
            ctx.live_seen = true;
            if let Some(used) = used {
                ctx.occupancy = ContextOccupancy::Measured(used);
                ctx.observed_in_turn = true;
                if ctx.compaction_in_progress {
                    ctx.post_compact_usage_seen = true;
                }
            }
            let prev_window = ctx.effective_window();
            if let Some(window) = window {
                ctx.live_window = Some(window);
            } else if has_pressure {
                ctx.live_window = None;
            }
            let now_window = ctx.effective_window();
            (
                now_window.filter(|&w| Some(w) != prev_window),
                ctx.snapshot(),
            )
        };
        if let Some(window) = changed_window {
            self.emit(Event::Window(window));
        }
        self.emit(Event::Context(snapshot));
    }

    fn token_usage_notified(&self, params: &Value) {
        let usage = parse_token_usage(params);
        let cumulative = parse_cumulative_tokens(params);
        {
            let mut fold = lock(&self.fold);
            let turn = text(Some(params), "turnId");
            if !fold.turn.is_empty() && !turn.is_empty() && fold.turn != turn {
                return;
            }
            fold.last_completion_usage = Some(usage);
        }
        if let Some(tokens) = cumulative {
            self.emit(Event::SessionTokens(tokens));
        }
    }

    fn model_changed_notified(&self, params: &Value) {
        let model_id = text(Some(params), "modelId");
        if model_id.is_empty() {
            return;
        }
        if lock(&self.runtime_identity).record_runtime(&self.requested_key, &model_id) {
            bump_model_identity_revision();
        }
        let fallback = self.model_limits.get(&model_id);
        let (changed_window, snapshot) = {
            let mut ctx = lock(&self.context);
            if ctx.model_id == model_id {
                return;
            }
            ctx.model_id = model_id;
            let prev_window = ctx.effective_window();
            ctx.live_window = None;
            ctx.fallback_window = fallback;
            let now_window = ctx.effective_window();
            (
                now_window.filter(|&w| Some(w) != prev_window),
                ctx.snapshot(),
            )
        };
        if let Some(window) = changed_window {
            self.emit(Event::Window(window));
        }
        self.emit(Event::Context(snapshot));
    }

    /// Remembers that the host or session closed so any background wait fails
    /// promptly instead of hanging.
    fn mark_closed(&self, failure: Failure) {
        let mut left = lock(&self.left);
        if left.closed.is_none() {
            left.closed = Some(failure);
        }
    }

    /// Remembers a call the agent moved to the background.
    fn leave_running(&self, item: &Value) {
        let id = text(Some(item), "itemId");
        let mut left = lock(&self.left);
        let call = text(Some(item), "callId");
        if !call.is_empty() {
            left.running.insert(call, id.clone());
        }
        left.running.insert(id.clone(), id);
    }

    /// The item of a call left running that `key` (an item id or a
    /// provider call id) names, forgetting it: its end is being reported.
    fn left_running(&self, key: &str) -> Option<String> {
        let mut left = lock(&self.left);
        let item = left.running.get(key).cloned()?;
        left.running.retain(|_, running| *running != item);
        left.done.push(item.clone());
        let excess = left.done.len().saturating_sub(256);
        left.done.drain(..excess);
        Some(item)
    }

    /// Whether an item is a call that was moved to the background in some
    /// turn of this session: one still running, or one whose end has been
    /// passed on. Nothing more is said of it as a call of the turn at hand.
    fn was_left_running(&self, item: &str) -> bool {
        let left = lock(&self.left);
        left.running.contains_key(item) || left.done.iter().any(|done| done == item)
    }

    /// Passes on how a call left running ended: in the turn that is open,
    /// or, with none open (or if the turn's receiver already closed), kept
    /// for whoever asks ([`agents::BackgroundEnds`]).
    fn ended_in_background(&self, end: ToolEnd) {
        let unsent = {
            let mut fold = lock(&self.fold);
            match &fold.events {
                // A compaction's receiver has no use for it.
                Some(events) if !fold.compacting => {
                    match events.send(Event::BackgroundFinished(end)) {
                        Ok(()) => None,
                        Err(mpsc::SendError(Event::BackgroundFinished(end))) => {
                            fold.events = None;
                            Some(end)
                        }
                        Err(_) => None,
                    }
                }
                _ => Some(end),
            }
        };
        if let Some(end) = unsent {
            lock(&self.left).ended.push(end);
        }
    }

    fn emit(&self, event: Event) {
        let mut fold = lock(&self.fold);
        let last = matches!(event, Event::Finished(_));
        if let Some(events) = &fold.events {
            let _ = events.send(event);
        }
        if last {
            fold.events = None;
            fold.turn.clear();
            fold.compacting = false;
        }
    }

    fn notified(&self, method: &str, params: &Value) {
        match method {
            "item/started" | "item/updated" | "item/completed" => {
                if let Some(item) = params.get("item") {
                    self.item(item, method == "item/completed");
                }
            }
            "item/delta" => self.delta(params),
            "session/contextUsage" => self.context_usage_notified(params),
            "session/tokenUsage" => self.token_usage_notified(params),
            "session/modelChanged" => self.model_changed_notified(params),
            "approval/request" | "approval/requested" => self.approval(params),
            "approval/resolved" => self.settled(&text(Some(params), "approvalId")),
            "userInput/request" | "userInput/requested" => self.question(params),
            "userInput/settled" => self.settled(&text(Some(params), "userInputId")),
            "turn/completed" => self.turn_completed(params),
            "session/closed" => {
                self.mark_closed(Failure::other("Muse Code closed the session."));
                let open = !lock(&self.fold).turn.is_empty();
                if open {
                    self.emit(Event::Finished(Finish::failed(Failure::other(
                        "Muse Code closed the session in the middle of the turn.",
                    ))));
                }
            }
            _ => {}
        }
    }

    fn item(&self, item: &Value, completed: bool) {
        let id = text(Some(item), "itemId");
        let kind = text(Some(item), "kind");
        let status = text(Some(item), "status");
        let terminal = completed || (!status.is_empty() && status != "inProgress");
        // The end of a call that was moved to the background, whenever it
        // comes: as the call's own item reaching its end, or as the item
        // Muse Code adds for a background command that finished.
        if kind == "toolCall"
            && terminal
            && let Some(left) = self.left_running(&id)
        {
            return self.ended_in_background(tool_end(&left, item, &status, false));
        }
        if kind == "toolCall" && self.was_left_running(&id) {
            return;
        }
        if kind == "backgroundTerminalCompletion" {
            let facts = item.get("backgroundTerminalCompletion");
            let ended = text(facts, "terminalStatus");
            if (terminal || !ended.is_empty())
                && let Some(left) = self.left_running(&text(facts, "toolCallId"))
            {
                let code = facts
                    .and_then(|facts| facts.get("exitCode"))
                    .and_then(Value::as_i64);
                let failed = (!ended.is_empty() && ended != "completed")
                    || code.is_some_and(|code| code != 0);
                let mut output = text(facts, "output");
                if let Some(code) = code.filter(|code| *code != 0) {
                    output = format!("{output}\nexit code {code}").trim().to_owned();
                }
                if failed && output.is_empty() {
                    output = format!("The command ended as {ended}.");
                }
                self.ended_in_background(ToolEnd {
                    id: left,
                    output,
                    is_error: failed,
                    ..ToolEnd::default()
                });
            }
            return;
        }
        let mut events = Vec::new();
        let mut left_running = false;
        let mut compaction_started = false;
        let mut compaction_finished: Option<(bool, Option<u64>)> = None;
        {
            let mut fold = lock(&self.fold);
            let spoke = fold.spoke;
            let asked_to_compact = fold.compacting;
            let mut spoke_now = false;
            let mut compacted_now = false;
            let state = fold.items.entry(id.clone()).or_default();
            state.kind.clone_from(&kind);
            match kind.as_str() {
                "agentMessage" => {
                    // Whatever the deltas did not carry arrives with the
                    // completed item.
                    if terminal && !state.finished {
                        let full = text(Some(item), "text");
                        let have = state.streamed;
                        let total = full.chars().count();
                        if total > have {
                            let rest = full.chars().skip(have).collect::<String>();
                            let lead = if have == 0 && spoke { "\n\n" } else { "" };
                            events.push(Event::Text(format!("{lead}{rest}")));
                            state.streamed = total;
                        }
                        state.finished = true;
                        spoke_now = total > 0;
                    }
                }
                "reasoning" => {
                    if terminal && !state.finished {
                        let full = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                            .unwrap_or_default();
                        let have = state.streamed;
                        if full.chars().count() > have {
                            events.push(Event::Thinking(full.chars().skip(have).collect()));
                        }
                        state.finished = true;
                    }
                }
                "toolCall" | "subagent" | "webSearch" => {
                    if !state.announced {
                        state.announced = true;
                        events.push(Event::ToolStarted(tool_start(&id, &kind, item)));
                    }
                    // A call the agent moved to the background keeps
                    // running on its own. Its part in the turn ends here;
                    // how the command ended is reported when it does.
                    let backgrounded =
                        !terminal && item.get("background").and_then(Value::as_bool) == Some(true);
                    if (terminal || backgrounded) && !state.finished {
                        state.finished = true;
                        left_running = backgrounded;
                        events.push(Event::ToolFinished(tool_end(
                            &id,
                            item,
                            &status,
                            backgrounded,
                        )));
                    }
                }
                // Muse Code summarised its own context to make room.
                "compaction" => {
                    if !terminal && !state.announced {
                        state.announced = true;
                        compaction_started = true;
                    }
                    if terminal && !state.finished {
                        state.finished = true;
                        let outcome = text(Some(item), "outcome");
                        let trigger = text(Some(item), "trigger");
                        let reason = text(Some(item), "reason");
                        let tokens_before = item.get("tokensBefore").and_then(Value::as_u64);
                        let tokens_after = item.get("tokensAfter").and_then(Value::as_u64);
                        let origin = if asked_to_compact && trigger != "auto" {
                            CompactionOrigin::GoshCoder
                        } else if trigger == "manual" {
                            CompactionOrigin::ExternalManual
                        } else {
                            CompactionOrigin::Automatic
                        };
                        let compacted =
                            !matches!(outcome.as_str(), "failed" | "cancelled" | "noop");
                        compacted_now = compacted;
                        compaction_finished = Some((compacted, tokens_after));
                        if let Some(notice) = compaction_notice(
                            origin,
                            &outcome,
                            &reason,
                            tokens_before,
                            tokens_after,
                        ) {
                            events.push(Event::Notice(notice));
                        }
                        if origin == CompactionOrigin::GoshCoder {
                            events.push(Event::Finished(Finish {
                                outcome: Outcome::Completed,
                                usage: llm::Usage::default(),
                            }));
                        }
                    }
                }
                "systemNotice" => {
                    let severity = text(Some(item), "noticeSeverity");
                    if terminal
                        && !state.finished
                        && matches!(severity.as_str(), "warning" | "error")
                    {
                        state.finished = true;
                        let words = [text(Some(item), "text"), text(Some(item), "fallbackText")]
                            .into_iter()
                            .find(|words| !words.is_empty());
                        if let Some(words) = words {
                            events.push(Event::Notice(words));
                        }
                    }
                }
                _ => {}
            }
            fold.spoke |= spoke_now;
            if compacted_now {
                fold.compacted_in_turn = true;
                fold.last_completion_usage = None;
            }
        }
        if compaction_started {
            let mut ctx = lock(&self.context);
            ctx.compaction_in_progress = true;
            ctx.post_compact_usage_seen = false;
        }
        // Update live context BEFORE emitting compaction events so callers
        // waiting on `Event::Finished` (such as `/compact`) immediately read
        // post-compaction occupancy.
        let mut post_compact_context = None;
        if let Some((compacted, tokens_after)) = compaction_finished {
            let mut ctx = lock(&self.context);
            if compacted {
                ctx.live_seen = true;
                if !ctx.post_compact_usage_seen {
                    ctx.occupancy = match tokens_after {
                        Some(after) => ContextOccupancy::Measured(after),
                        None => ContextOccupancy::UnknownAfterCompaction,
                    };
                }
                post_compact_context = Some(ctx.snapshot());
            }
            ctx.compaction_in_progress = false;
            ctx.post_compact_usage_seen = false;
        }
        if left_running {
            self.leave_running(item);
        }
        if let Some(snapshot) = post_compact_context {
            self.emit(Event::Context(snapshot));
        }
        for event in events {
            self.emit(event);
        }
    }

    fn delta(&self, params: &Value) {
        let id = text(Some(params), "itemId");
        let delta = text(Some(params), "delta");
        if delta.is_empty() {
            return;
        }
        let field = params
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("text");
        let event = {
            let mut fold = lock(&self.fold);
            let spoke = fold.spoke;
            let mut spoke_now = false;
            let Some(state) = fold.items.get_mut(&id) else {
                return;
            };
            let event = match (state.kind.as_str(), field) {
                ("agentMessage", "text") => {
                    let lead = if state.streamed == 0 && spoke {
                        "\n\n"
                    } else {
                        ""
                    };
                    state.streamed += delta.chars().count();
                    spoke_now = true;
                    Some(Event::Text(format!("{lead}{delta}")))
                }
                ("reasoning", field) if field.starts_with("summary") => {
                    // Parts are joined by a blank line in the full text.
                    let lead = if state.streamed > 0 && state.part != field {
                        "\n\n"
                    } else {
                        ""
                    };
                    state.part = field.to_owned();
                    state.streamed += delta.chars().count() + lead.chars().count();
                    Some(Event::Thinking(format!("{lead}{delta}")))
                }
                ("toolCall", "output") => Some(Event::ToolOutput { id, delta }),
                _ => None,
            };
            fold.spoke |= spoke_now;
            event
        };
        if let Some(event) = event {
            self.emit(event);
        }
    }

    fn approval(&self, params: &Value) {
        let approval = text(Some(params), "approvalId");
        let requirement = params
            .get("currentRequirementId")
            .cloned()
            .unwrap_or(Value::Null);
        let index = requirement
            .get("sourceIndex")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let id = format!("{approval}#{index}");
        {
            let mut fold = lock(&self.fold);
            let known = fold.asks.entry(approval.clone()).or_default();
            // The request arrives both as a request and as a view event.
            if known.contains(&id) {
                return;
            }
            known.push(id.clone());
        }
        let subject = params.get("subject");
        let kind = text(subject, "kind");
        let tool = text(Some(params), "toolName");
        let (title, detail) = match kind.as_str() {
            "shell" => {
                // A pipeline is approved a command at a time.
                let stage = subject
                    .and_then(|subject| subject.get("stages"))
                    .and_then(Value::as_array)
                    .and_then(|stages| {
                        stages.iter().find(|stage| {
                            stage
                                .get("requirementId")
                                .and_then(|id| id.get("sourceIndex"))
                                .and_then(Value::as_u64)
                                == Some(index)
                        })
                    });
                let total = stage
                    .and_then(|stage| stage.get("totalStages"))
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                let command = text(subject, "command");
                let title = if total > 1 {
                    format!("Run this command? (part {} of {total})", index + 1)
                } else {
                    "Run this command?".to_owned()
                };
                let part = stage
                    .and_then(|stage| stage.get("argv"))
                    .and_then(Value::as_array)
                    .map(|argv| {
                        argv.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|part| total > 1 && !part.is_empty());
                let detail = match part {
                    Some(part) => format!("{part}\n\nin: {command}"),
                    None => command,
                };
                (title, detail)
            }
            "fileAccess" => {
                let access = text(subject, "access");
                let verb = if access == "write" { "Change" } else { "Read" };
                (format!("{verb} this file?"), text(subject, "path"))
            }
            "network" => {
                let mut host = text(subject, "host");
                if let Some(port) = subject
                    .and_then(|subject| subject.get("port"))
                    .and_then(Value::as_u64)
                {
                    host = format!("{host}:{port}");
                }
                ("Reach this host?".to_owned(), host)
            }
            _ => (
                format!("Allow {}?", if tool.is_empty() { "this" } else { &tool }),
                text(Some(params), "rawArgs"),
            ),
        };
        let choices = params
            .get("availableChoices")
            .and_then(Value::as_array)
            .map(|choices| {
                choices
                    .iter()
                    .map(|choice| {
                        let decision = text(Some(choice), "decision");
                        let scope = text(Some(choice), "scope");
                        let preview = text(Some(choice), "rulePreview");
                        Choice {
                            id: text(Some(choice), "choiceId"),
                            label: text(Some(choice), "label"),
                            allows: decision.starts_with("approved"),
                            note: if !preview.is_empty() {
                                preview
                            } else {
                                match scope.as_str() {
                                    "session" => "for the rest of this session".to_owned(),
                                    "localPersistent" => "saved on this computer".to_owned(),
                                    _ => String::new(),
                                }
                            },
                            takes_feedback: choice.get("acceptsFeedback").and_then(Value::as_bool)
                                == Some(true),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.emit(Event::Asked(Ask {
            id,
            tool: Some(text(Some(params), "itemId")).filter(|item| !item.is_empty()),
            title,
            detail,
            kind: AskKind::Approval(choices),
            token: json!({"approvalId": approval, "requirementId": requirement}),
        }));
    }

    fn question(&self, params: &Value) {
        let prompt = text(Some(params), "userInputId");
        {
            let mut fold = lock(&self.fold);
            let known = fold.asks.entry(prompt.clone()).or_default();
            if !known.is_empty() {
                return;
            }
            known.push(prompt.clone());
        }
        let questions = params
            .get("questions")
            .and_then(Value::as_array)
            .map(|questions| {
                questions
                    .iter()
                    .map(|question| Question {
                        id: text(Some(question), "id"),
                        header: text(Some(question), "header"),
                        text: text(Some(question), "question"),
                        options: question
                            .get("options")
                            .and_then(Value::as_array)
                            .map(|options| {
                                options
                                    .iter()
                                    .map(|option| {
                                        (
                                            text(Some(option), "label"),
                                            text(Some(option), "description"),
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        multiple: text(question.get("selection"), "mode") == "multiple",
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        self.emit(Event::Asked(Ask {
            id: prompt.clone(),
            tool: Some(text(Some(params), "itemId")).filter(|item| !item.is_empty()),
            title: "A question".to_owned(),
            detail: String::new(),
            kind: AskKind::Questions(questions),
            token: json!({"userInputId": prompt}),
        }));
    }

    fn settled(&self, owner: &str) {
        let ids = lock(&self.fold).asks.remove(owner).unwrap_or_default();
        for id in ids {
            self.emit(Event::Settled { id });
        }
    }

    fn turn_completed(&self, params: &Value) {
        let (last_completion_usage, compacted_in_turn) = {
            let fold = lock(&self.fold);
            let turn = text(Some(params), "turnId");
            if !fold.turn.is_empty() && !turn.is_empty() && fold.turn != turn {
                return;
            }
            (fold.last_completion_usage.clone(), fold.compacted_in_turn)
        };
        let (occupancy, observed_in_turn) = {
            let ctx = lock(&self.context);
            (ctx.occupancy, ctx.observed_in_turn)
        };
        let usage = if let Some(mut last) = last_completion_usage {
            if let ContextOccupancy::Measured(used) = occupancy {
                last.total_tokens = used;
            }
            last
        } else if observed_in_turn || compacted_in_turn {
            match occupancy {
                ContextOccupancy::Measured(used) => llm::Usage {
                    input: used,
                    total_tokens: used,
                    ..llm::Usage::default()
                },
                ContextOccupancy::UnknownAfterCompaction | ContextOccupancy::Unreported => {
                    llm::Usage::default()
                }
            }
        } else {
            parse_turn_usage(params)
        };
        let outcome = match text(Some(params), "terminal").as_str() {
            "completed" => Outcome::Completed,
            "cancelled" => Outcome::Cancelled,
            _ => {
                if let Some(quota) = params.get("error").and_then(|error| error.get("quota")) {
                    record_muse_quota_error(&self.allowance, quota, now_epoch_ms());
                }
                Outcome::Failed(turn_failure(params))
            }
        };
        self.emit(Event::Finished(Finish { outcome, usage }));
    }
}

fn turn_failure(params: &Value) -> Failure {
    let error = params.get("error");
    let kind = text(error, "kind");
    let message = [text(error, "message"), text(Some(params), "reason")]
        .into_iter()
        .find(|message| !message.is_empty())
        .unwrap_or_else(|| "the turn failed without saying why".to_owned());
    if kind == "authRequired" {
        return Failure::new(FailureKind::SignedOut, SIGNED_OUT);
    }
    if let Some(quota) = error.and_then(|error| error.get("quota")) {
        let resets = quota
            .get("resetsAtMs")
            .and_then(Value::as_i64)
            .map(|at| {
                let minutes = (at - now_millis()).max(0) / 60_000;
                if minutes >= 120 {
                    format!(" It resets in about {} hours.", minutes / 60)
                } else {
                    format!(" It resets in about {minutes} minutes.")
                }
            })
            .unwrap_or_default();
        return Failure::new(
            FailureKind::Quota,
            format!(
                "Muse Code's usage allowance is used up.{resets} GoshCoder does not switch to another account or to pay-as-you-go on its own. ({message})"
            ),
        );
    }
    Failure::other(format!("Muse Code: {message}"))
}

fn tool_start(id: &str, kind: &str, item: &Value) -> ToolStart {
    let mut arguments = BTreeMap::new();
    let name = match kind {
        "toolCall" => {
            // The model's argument JSON, verbatim; almost-JSON is kept as
            // text.
            let raw = text(Some(item), "args");
            match serde_json::from_str::<Map<String, Value>>(&raw) {
                Ok(object) => arguments.extend(object),
                Err(_) if !raw.is_empty() => {
                    arguments.insert("arguments".to_owned(), Value::String(raw));
                }
                Err(_) => {}
            }
            let tool = text(Some(item), "tool");
            if tool.is_empty() {
                "tool".to_owned()
            } else {
                tool
            }
        }
        "subagent" => {
            arguments.insert("objective".to_owned(), json!(text(Some(item), "objective")));
            let role = text(Some(item), "role");
            if !role.is_empty() {
                arguments.insert("role".to_owned(), json!(role));
            }
            "subagent".to_owned()
        }
        other => other.to_owned(),
    };
    let label = [
        text(Some(item), "bashTitle"),
        text(item.get("displayLabel"), "neutral"),
        text(Some(item), "fallbackText"),
    ]
    .into_iter()
    .find(|label| !label.is_empty())
    .unwrap_or_default();
    ToolStart {
        id: id.to_owned(),
        activity: agents::classify(&name, &arguments),
        name,
        arguments,
        label,
    }
}

fn tool_end(id: &str, item: &Value, status: &str, backgrounded: bool) -> ToolEnd {
    let is_error = matches!(status, "failed" | "rejected" | "timedOut" | "cancelled");
    let mut output = text(Some(item), "visibleOutput");
    let reason = text(Some(item), "failureReason");
    if is_error && !reason.is_empty() {
        output = if output.is_empty() {
            reason
        } else {
            format!("{output}\n{reason}")
        };
    }
    if output.is_empty() {
        output = [
            text(Some(item), "statusLine"),
            text(Some(item), "fallbackText"),
        ]
        .into_iter()
        .find(|words| !words.is_empty())
        .unwrap_or_default();
    }
    if backgrounded && !is_error {
        output = if output.is_empty() {
            "Running in the background.".to_owned()
        } else {
            format!("{output}\n(still running in the background)")
        };
    }
    if status == "rejected" && output.is_empty() {
        output = "Not allowed.".to_owned();
    }
    if output.is_empty()
        && let Some(summary) = item.get("patchSummary")
    {
        let count = |name: &str| summary.get(name).and_then(Value::as_u64).unwrap_or(0);
        output = format!(
            "{} file(s) changed, +{} -{}",
            count("files"),
            count("added"),
            count("removed")
        );
    }
    ToolEnd {
        id: id.to_owned(),
        output,
        is_error,
        diff: String::new(),
        background: backgrounded && !is_error,
    }
}

// ---------------------------------------------------------------------------
// Driver, session and control

/// Muse Code, driven over `muse serve`.
pub struct MuseDriver {
    launcher: Launcher,
    host: Mutex<Option<Arc<Host>>>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<MuseRuntimeIdentity>>,
    openings: agents::Openings,
    notes: Option<agents::ModelNotes>,
}

impl MuseDriver {
    /// The driver for the `muse` program on this computer.
    pub fn new(lookup: agents::Lookup) -> Self {
        Self::with_launcher(Arc::new(move || {
            let binary = find_binary(|name| lookup(name))
                .ok_or_else(|| Failure::new(FailureKind::NotInstalled, NOT_INSTALLED))?;
            spawn_host(&binary)
        }))
    }

    pub fn with_launcher(launcher: Launcher) -> Self {
        Self {
            launcher,
            host: Mutex::new(None),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            openings: agents::Openings::default(),
            notes: None,
        }
    }

    /// Tells `notes` the models Muse Code lists, each time it is started.
    #[must_use]
    pub fn noting(mut self, notes: agents::ModelNotes) -> Self {
        self.notes = Some(notes);
        self
    }

    /// The running host, started and greeted if there is none.
    fn host(&self) -> Result<Arc<Host>, Failure> {
        {
            let slot = lock(&self.host);
            if let Some(host) = slot.as_ref()
                && host.alive.load(Ordering::Acquire)
            {
                return Ok(Arc::clone(host));
            }
        }
        // R25 §3.4: Release `self.host` strictly BEFORE launching, greeting, or calling
        // `host.stop()` during protocol-capability retry or handshake failure!
        let greet = |host: &Arc<Host>, session_mcp: bool| {
            let mut capabilities = json!({"userInputDialogs": true});
            if session_mcp {
                capabilities["requestedCapabilities"] = json!(["sessionMcp"]);
            }
            host.call(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "goshcoder",
                        "title": "GoshCoder",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "capabilities": capabilities,
                }),
                START_TIMEOUT,
            )
        };
        let mut host = Host::start(
            (self.launcher)()?,
            Arc::clone(&self.allowance),
            Arc::clone(&self.runtime_identity),
        );
        let mut answer = greet(&host, true);
        if matches!(answer, Ok(Err(_))) {
            host.stop();
            host = Host::start(
                (self.launcher)()?,
                Arc::clone(&self.allowance),
                Arc::clone(&self.runtime_identity),
            );
            answer = greet(&host, false);
        } else {
            host.session_mcp.store(true, Ordering::Release);
        }
        let greeted = answer
            .and_then(|answer| answer.map_err(|error| error.failure("start a connection")))
            .and_then(|_| host.notify("initialized"));
        if let Err(failure) = greeted {
            host.stop();
            return Err(failure);
        }
        // R26-P1-13: Extract any displaced dead host via `Option::replace` and drop it strictly
        // AFTER leaving `self.host` so `Host::drop()` -> `stop()` NEVER executes under `self.host`!
        let (redundant, displaced) = {
            let mut slot = lock(&self.host);
            if let Some(existing) = slot.as_ref()
                && existing.alive.load(Ordering::Acquire)
            {
                (Some(Arc::clone(existing)), None)
            } else {
                let prev = slot.replace(Arc::clone(&host));
                (None, prev)
            }
        };
        drop(displaced);
        if let Some(existing) = redundant {
            host.stop();
            return Ok(existing);
        }
        // Ask `model/list` once in the background for context limits, display
        // labels, and default model identity (forwarding to `notes` when set).
        {
            let listing = Arc::clone(&host);
            let notes = self.notes.clone();
            thread::spawn(move || {
                if let Ok(listed) = listing.request("model/list", json!({}), REQUEST_TIMEOUT) {
                    listing.record_model_limits(&listed);
                    if let Some(notes) = notes {
                        notes(PROVIDER_ID, &listed_models(&listed));
                    }
                }
            });
        }
        // Ask for initial subscription allowance once in the background without
        // blocking startup; failures are ignored (pay-as-you-go or unsupported).
        // Capture the slot revision up front so a delayed initial reply can
        // never overwrite a newer `usage/changed` push or `clear_allowance()`.
        {
            let usage_host = Arc::clone(&host);
            let rev = usage_host.allowance.revision();
            thread::spawn(move || {
                if let Ok(read) = usage_host.request("usage/read", json!({}), REQUEST_TIMEOUT)
                    && let Some(snapshot) = parse_muse_usage(&read, now_epoch_ms())
                {
                    usage_host.allowance.set_if_unchanged(rev, snapshot);
                }
            });
        }
        Ok(host)
    }

    /// The models Muse Code offers, as it lists them: `(id, label)`.
    pub fn models(&self) -> Result<Vec<(String, String)>, Failure> {
        let host = self.host()?;
        let listed = host.request("model/list", json!({}), REQUEST_TIMEOUT)?;
        host.record_model_limits(&listed);
        Ok(listed_models(&listed))
    }

    /// The plan's allowance as Muse Code last saw it, in words; `None` when
    /// it reports none (pay-as-you-go, or nothing observed yet).
    pub fn usage(&self) -> Option<String> {
        let rev = self.allowance.revision();
        let read = self
            .host()
            .ok()?
            .request("usage/read", json!({}), REQUEST_TIMEOUT)
            .ok()?;
        if let Some(snapshot) = parse_muse_usage(&read, now_epoch_ms()) {
            self.allowance.set_if_unchanged(rev, snapshot);
        }
        let usage = read.get("usage")?;
        let percent = |block: &str| {
            usage
                .get(block)
                .and_then(|block| block.get("usedPercent"))
                .and_then(Value::as_u64)
        };
        let tier = text(Some(usage), "tier");
        Some(format!(
            "plan {}: {}% of the current window and {}% of the week used",
            if tier.is_empty() { "unknown" } else { &tier },
            percent("window")?,
            percent("weekly")?
        ))
    }
}

impl Driver for MuseDriver {
    fn provider(&self) -> &'static str {
        PROVIDER_ID
    }

    fn prefix(&self) -> &'static str {
        PREFIX
    }

    fn name(&self) -> &'static str {
        NAME
    }

    /// `session/start` and `session/resume` take `config.mcpServers`, on a
    /// connection that asked for the `sessionMcp` capability.
    fn takes_mcp_servers(&self) -> bool {
        true
    }

    fn allowance(&self) -> Option<AllowanceSnapshot> {
        self.allowance.get()
    }

    fn supports_allowance_refresh(&self) -> bool {
        true
    }

    fn refresh_allowance(
        &self,
        cancellation: &crate::agent::CancellationToken,
    ) -> Option<AllowanceSnapshot> {
        if cancellation.is_cancelled() {
            return None;
        }
        // Only query an already-running host; never spawn Muse solely to poll usage.
        let host = {
            let slot = lock(&self.host);
            slot.as_ref()
                .filter(|host| host.alive.load(Ordering::Acquire))
                .cloned()
        }?;
        let rev = self.allowance.revision();
        if let Ok(read) = host.request("usage/read", json!({}), Duration::from_secs(5)) {
            if cancellation.is_cancelled() {
                return None;
            }
            if let Some(snapshot) = parse_muse_usage(&read, now_epoch_ms()) {
                self.allowance.set_if_unchanged(rev, snapshot);
            }
        }
        self.allowance()
    }

    fn clear_allowance(&self) {
        self.allowance.clear();
    }

    fn resolve_model_identity(
        &self,
        requested_model: &str,
        cwd: Option<&Path>,
    ) -> ResolvedAgentIdentity {
        let req_key = normalize_requested_model_key(requested_model);
        let cfg = resolve_agent_model_identity(PROVIDER_ID, requested_model, cwd);
        let rt = lock(&self.runtime_identity);
        if let Some(verified_id) = rt.by_requested.get(&req_key) {
            return ResolvedAgentIdentity {
                requested_id: cfg.requested_id,
                resolved_id: Some(verified_id.clone()),
                official_display_name: rt.catalog_names.get(verified_id).cloned(),
                source: ModelIdentitySource::VerifiedRuntime,
                billing_detail: None,
                effective_effort: None,
                effort_clamped_from: None,
            };
        }
        if cfg.resolved_id.is_some() {
            let official_display_name = cfg
                .resolved_id
                .as_deref()
                .and_then(|id| rt.catalog_names.get(id).cloned());
            return ResolvedAgentIdentity {
                official_display_name,
                ..cfg
            };
        }
        if agents::is_generic_default_id(requested_model)
            && let Some(cat_def) = rt.catalog_default.clone()
        {
            return ResolvedAgentIdentity {
                requested_id: cfg.requested_id,
                official_display_name: rt.catalog_names.get(&cat_def).cloned(),
                resolved_id: Some(cat_def),
                source: ModelIdentitySource::ConfiguredAgent,
                billing_detail: None,
                effective_effort: None,
                effort_clamped_from: None,
            };
        }
        cfg
    }

    fn rest(&self) {
        let mut to_stop = None;
        self.openings.unless_opening(|| {
            let mut slot = lock(&self.host);
            if let Some(host) = slot.as_ref()
                && lock(&host.sessions).is_empty()
            {
                to_stop = slot.take();
            }
        });
        if let Some(host) = to_stop {
            host.stop();
        }
    }

    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
        let _opening = self.openings.begin();
        let host = self.host()?;
        let requested_key = normalize_requested_model_key(&spec.model);
        let mut params = Map::new();
        params.insert("commandId".to_owned(), json!(command_id()));
        if let Some(model) = spec.model_choice() {
            params.insert("modelId".to_owned(), json!(model));
        }
        let permissions = match spec.role {
            Role::Consult => Permissions::ReadOnly,
            Role::Coding => spec.permissions,
        };
        // Muse Code takes a session's permission profile when the session
        // is started or resumed, by the id of one of its own profiles.
        let profile = match permissions {
            Permissions::ReadOnly => Some(READ_ONLY_PROFILE),
            Permissions::Full => Some(UNRESTRICTED_PROFILE),
            Permissions::Ask => None,
        };
        let mut notice = None;
        let mut profile_refused_readonly = false;
        let mut enforced_readonly = permissions == Permissions::ReadOnly;
        let (method, mut params) = match &spec.resume {
            Some(session) => {
                params.insert("sessionId".to_owned(), json!(session));
                // The transcript is GoshCoder's to show; only the state.
                params.insert("excludeItems".to_owned(), json!(true));
                ("session/resume", params)
            }
            None => {
                params.insert(
                    "workspaceRoot".to_owned(),
                    json!(spec.cwd.to_string_lossy()),
                );
                ("session/start", params)
            }
        };
        if permissions == Permissions::ReadOnly && spec.resume.is_none() {
            // Nothing that needs permission is allowed, and nobody is
            // asked.
            params.insert("approvalMode".to_owned(), json!("denyUnmatched"));
        }
        // The servers that go with the work, in Muse Code's own shape.
        let (servers, mut left_out) = session_servers(&spec.mcp_servers);
        let mut with_servers = !servers.is_empty();
        if with_servers && !host.session_mcp.load(Ordering::Acquire) {
            with_servers = false;
            left_out = spec
                .mcp_servers
                .iter()
                .map(|server| {
                    format!(
                        "{} (this Muse Code does not take a session's own servers)",
                        server.name
                    )
                })
                .collect();
        }
        let answer = loop {
            let mut attempt = params.clone();
            attempt.insert("commandId".to_owned(), json!(command_id()));
            if with_servers {
                attempt.insert("config".to_owned(), json!({"mcpServers": servers}));
            }
            if let Some(profile) = profile {
                attempt.insert("permissionProfile".to_owned(), json!(profile));
            }
            match host.call(method, Value::Object(attempt), START_TIMEOUT)? {
                Ok(answer) => break answer,
                // The session is refused over its servers: it is started
                // without them, and the user is told which and why.
                Err(refusal) if with_servers && refusal.refuses_servers() => {
                    with_servers = false;
                    let why = if refusal.reason.is_empty() {
                        refusal.message.clone()
                    } else {
                        refusal.reason.clone()
                    };
                    left_out = spec
                        .mcp_servers
                        .iter()
                        .map(|server| format!("{} (Muse Code refused it: {why})", server.name))
                        .collect();
                }
                Err(refusal) if profile.is_none() => return Err(refusal.failure(method)),
                // A host that will not give the profile. A read-only
                // session still has the approval mode above; one that
                // was to run without asking gets approvals switched
                // off and keeps Muse Code's sandbox, and says so.
                Err(refusal) => {
                    params.insert("commandId".to_owned(), json!(command_id()));
                    if permissions == Permissions::ReadOnly {
                        profile_refused_readonly = true;
                    } else if permissions == Permissions::Full {
                        if spec.resume.is_none() {
                            params.insert("approvalMode".to_owned(), json!("allowAll"));
                        }
                        notice = Some(format!(
                            "Muse Code would not start this session with its Unrestricted profile ({}). It runs with every approval given but Muse Code's sandbox still on, which is less than the full access asked for.",
                            refusal.message
                        ));
                    }
                    if with_servers {
                        params.insert("config".to_owned(), json!({"mcpServers": servers}));
                    }
                    break host.request(method, Value::Object(params), START_TIMEOUT)?;
                }
            }
        };
        let session = text(answer.get("session"), "sessionId");
        if session.is_empty() {
            return Err(Failure::protocol(
                "Muse Code started a session without saying which.",
            ));
        }
        let reported_model = text(answer.get("session"), "modelId");
        if !reported_model.is_empty()
            && lock(&self.runtime_identity).record_runtime(&requested_key, &reported_model)
        {
            bump_model_identity_revision();
        }
        let effective_model = [
            reported_model,
            spec.model_choice().unwrap_or_default().to_owned(),
        ]
        .into_iter()
        .find(|model| !model.is_empty())
        .unwrap_or_default();
        let fallback_window = host.model_limits.get(&effective_model);
        let snapshot_usage = answer
            .pointer("/history/snapshot/state/contextUsage")
            .or_else(|| answer.get("contextUsage"));
        let (snap_used, snap_window) = snapshot_usage
            .map(context_usage_fields)
            .unwrap_or((None, None));
        let hydrated_from_answer = snap_used.is_some() || snap_window.is_some();
        let shared = Arc::new(Shared {
            session: session.clone(),
            requested_key,
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext {
                occupancy: snap_used
                    .map_or(ContextOccupancy::Unreported, ContextOccupancy::Measured),
                live_window: snap_window,
                fallback_window,
                model_id: effective_model,
                ..MuseContext::default()
            }),
            model_limits: Arc::clone(&host.model_limits),
            allowance: Arc::clone(&host.allowance),
            runtime_identity: Arc::clone(&self.runtime_identity),
            left: Mutex::new(Left::default()),
        });
        lock(&host.sessions).insert(session, Arc::clone(&shared));
        // A session resumed in read-only mode whose `:read-only` profile was
        // refused must still enforce `denyUnmatched` via `session/setApprovalMode`.
        if profile_refused_readonly && spec.resume.is_some() {
            let applied = host.request(
                "session/setApprovalMode",
                json!({"commandId": command_id(), "sessionId": shared.session, "mode": "denyUnmatched"}),
                REQUEST_TIMEOUT,
            );
            if applied.is_err() {
                enforced_readonly = false;
            }
        }
        // A session resumed to run without asking, on a host that would
        // not give the profile, has its approvals switched off instead.
        if notice.is_some() && spec.resume.is_some() {
            let allowed = host.request(
                "session/setApprovalMode",
                json!({"commandId": command_id(), "sessionId": shared.session, "mode": "allowAll"}),
                REQUEST_TIMEOUT,
            );
            if let Err(failure) = allowed {
                // Not opened after all, so nothing keeps the host up for it.
                lock(&host.sessions).remove(&shared.session);
                return Err(failure);
            }
        }
        // On resume with `excludeItems: true`, hydrate the latest durable
        // `session/contextUsage` / compaction state asynchronously via
        // `view/page` if the resume response carried no snapshot usage.
        if spec.resume.is_some() && !hydrated_from_answer {
            let host = Arc::clone(&host);
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                if let Ok(Ok(page)) = host.call(
                    "view/page",
                    json!({
                        "sessionId": shared.session,
                        "direction": "backward",
                        "limit": 50,
                    }),
                    Duration::from_secs(10),
                ) && let Some(events) = page.get("events").and_then(Value::as_array)
                {
                    shared.hydrate_from_page(events);
                }
            });
        }
        Ok(Box::new(MuseSession {
            host,
            shared,
            instructions: spec.instructions.clone(),
            read_only: spec.role == Role::Consult,
            enforced_readonly,
            notice,
            left_out,
        }))
    }
}

/// The user's MCP servers as `session/start` and `session/resume` take
/// them: by name, each a program or a server reached over streamable HTTP,
/// and each optional, so that one that does not start costs the session its
/// tools and not the session. What Muse Code has no form for is named.
fn session_servers(servers: &[agents::McpServer]) -> (Map<String, Value>, Vec<String>) {
    use crate::mcp_config::Transport;
    let mut given = Map::new();
    let mut left_out = Vec::new();
    for server in servers {
        let name = &server.name;
        let entry = match &server.transport {
            Transport::Stdio { cwd: Some(_), .. } => {
                left_out.push(format!(
                    "{name} (it is set to run in a directory of its own, which {NAME} cannot be told)"
                ));
                continue;
            }
            Transport::Stdio {
                command, args, env, ..
            } => json!({
                "transport": "stdio", "command": command, "args": args, "env": env,
                "mode": "optional",
            }),
            Transport::Http { url, headers } => json!({
                "transport": "streamableHttp", "url": url, "headers": headers,
                "mode": "optional",
            }),
            Transport::Sse { .. } => {
                left_out.push(format!("{name} (it takes no servers reached over SSE)"));
                continue;
            }
        };
        given.insert(name.clone(), entry);
    }
    (given, left_out)
}

struct MuseSession {
    host: Arc<Host>,
    shared: Arc<Shared>,
    /// Sent with the first message, then dropped.
    instructions: String,
    read_only: bool,
    enforced_readonly: bool,
    /// Said at the start of the first turn, then dropped.
    notice: Option<String>,
    /// Which of the MCP servers it was opened with it was not given.
    left_out: Vec<String>,
}

impl Session for MuseSession {
    fn id(&self) -> String {
        self.shared.session.clone()
    }

    fn holds_to_reading(&self) -> bool {
        self.enforced_readonly
    }

    fn mcp_left_out(&self) -> Vec<String> {
        self.left_out.clone()
    }

    fn send(&mut self, message: &str, effort: &str) -> Result<Running, Failure> {
        self.send_with(message, &[], effort)
    }

    fn takes_images(&self) -> bool {
        true
    }

    fn send_with(
        &mut self,
        message: &str,
        images: &[llm::ImageContent],
        effort: &str,
    ) -> Result<Running, Failure> {
        let mut words = message.to_owned();
        let instructions = std::mem::take(&mut self.instructions);
        if !instructions.trim().is_empty() {
            let rule = if self.read_only {
                "\n\nIn this session you only read and answer. Do not change files, and do not run commands that change anything."
            } else {
                ""
            };
            words = format!("{}{rule}\n\n---\n\n{words}", instructions.trim());
        }
        let (events, receiver) = mpsc::channel();
        {
            let mut fold = lock(&self.shared.fold);
            *fold = Fold {
                events: Some(events),
                ..Fold::default()
            };
        }
        let snapshot = {
            let mut ctx = lock(&self.shared.context);
            ctx.observed_in_turn = false;
            ctx.snapshot()
        };
        if let Some(notice) = self.notice.take() {
            self.shared.emit(Event::Notice(notice));
        }
        // Replay any window or context usage observed between turns (or via
        // resume hydration) so the bridge's model window table stays current.
        if let Some(window) = snapshot.window {
            self.shared.emit(Event::Window(window));
        }
        if snapshot.occupancy != ContextOccupancy::Unreported || snapshot.window.is_some() {
            self.shared.emit(Event::Context(snapshot));
        }
        // The words, then each picture as an `image` part: its base64 and
        // its media type.
        let mut input = Vec::with_capacity(images.len() + 1);
        if !words.is_empty() || images.is_empty() {
            input.push(json!({"type": "text", "text": words}));
        }
        input.extend(images.iter().map(|image| {
            json!({
                "type": "image",
                "mediaType": image.mime_type,
                "base64Data": image.data,
            })
        }));
        let mut params = json!({
            "commandId": command_id(),
            "sessionId": self.shared.session,
            "input": input,
        });
        let trimmed_effort = effort.trim();
        if !trimmed_effort.is_empty()
            && !trimmed_effort.eq_ignore_ascii_case("off")
            && !trimmed_effort.eq_ignore_ascii_case("none")
        {
            params["reasoningEffort"] = json!(trimmed_effort);
        }
        let started = match self.host.request("turn/start", params, REQUEST_TIMEOUT) {
            Ok(started) => started,
            Err(failure) => {
                lock(&self.shared.fold).events = None;
                return Err(failure);
            }
        };
        let turn = text(Some(&started), "turnId");
        lock(&self.shared.fold).turn.clone_from(&turn);
        Ok(Running {
            events: receiver,
            control: Arc::new(MuseControl {
                host: Arc::clone(&self.host),
                shared: Arc::clone(&self.shared),
                turn,
            }),
        })
    }

    /// `session/compact`: ends with a compaction item, or settles immediately
    /// when the server answers `status: "noop"`.
    fn compact(&mut self, _instructions: &str) -> Result<Option<Running>, Failure> {
        let (events, receiver) = mpsc::channel();
        *lock(&self.shared.fold) = Fold {
            events: Some(events),
            compacting: true,
            ..Fold::default()
        };
        let asked = self.host.request(
            "session/compact",
            json!({"commandId": command_id(), "sessionId": self.shared.session}),
            REQUEST_TIMEOUT,
        );
        let ack = match asked {
            Ok(ack) => ack,
            Err(failure) => {
                let mut fold = lock(&self.shared.fold);
                fold.events = None;
                fold.compacting = false;
                return Err(failure);
            }
        };
        if text(Some(&ack), "status") == "noop" {
            let reason = text(Some(&ack), "reason");
            let detail = if reason.is_empty() {
                String::new()
            } else {
                format!(" ({reason})")
            };
            self.shared.emit(Event::Notice(format!(
                "Muse Code had nothing to compact at GoshCoder's request{detail}."
            )));
            self.shared.emit(Event::Finished(Finish {
                outcome: Outcome::Completed,
                usage: llm::Usage::default(),
            }));
        }
        Ok(Some(Running {
            events: receiver,
            control: Arc::new(MuseControl {
                host: Arc::clone(&self.host),
                shared: Arc::clone(&self.shared),
                turn: String::new(),
            }),
        }))
    }

    /// Muse Code reports the end of a command it was told to run in the
    /// background: on the call's own item, and as an item of its own.
    fn background(&self) -> Option<Arc<dyn agents::BackgroundEnds>> {
        Some(Arc::clone(&self.shared) as Arc<dyn agents::BackgroundEnds>)
    }

    /// Live context occupancy and effective window from `session/contextUsage`
    /// notifications and compaction items.
    fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
        Some(Arc::clone(&self.shared) as Arc<dyn LiveContext>)
    }

    fn close(&mut self) {
        lock(&self.host.sessions).remove(&self.shared.session);
        if self.host.alive.load(Ordering::Acquire) {
            // Releases the session and stops what it was doing. Nothing
            // depends on the answer.
            let host = Arc::clone(&self.host);
            let session = self.shared.session.clone();
            thread::spawn(move || {
                let _ = host.call(
                    "session/leave",
                    json!({"commandId": command_id(), "sessionId": session, "stop": true}),
                    Duration::from_secs(10),
                );
            });
        }
        self.shared
            .emit(Event::Finished(Finish::failed(Failure::other(
                "The session was closed.",
            ))));
    }
}

struct MuseControl {
    host: Arc<Host>,
    shared: Arc<Shared>,
    turn: String,
}

impl Control for MuseControl {
    fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure> {
        let session = &self.shared.session;
        match (&ask.kind, reply) {
            (AskKind::Approval(_), Reply::Choice { id, feedback }) => {
                let mut params = json!({
                    "commandId": command_id(),
                    "sessionId": session,
                    "approvalId": ask.token.get("approvalId").cloned().unwrap_or(Value::Null),
                    "requirementId": ask.token.get("requirementId").cloned().unwrap_or(Value::Null),
                    "choiceId": id,
                });
                if !feedback.is_empty() {
                    params["feedback"] = json!(feedback);
                }
                self.host
                    .request("approval/decide", params, REQUEST_TIMEOUT)
                    .map(|_| ())
            }
            (AskKind::Questions(_), Reply::Answers(answers)) => {
                let answers = answers.iter().map(answer_value).collect::<Vec<_>>();
                self.host
                    .request(
                        "userInput/answer",
                        json!({
                            "commandId": command_id(),
                            "sessionId": session,
                            "userInputId": ask.token.get("userInputId").cloned().unwrap_or(Value::Null),
                            "answers": answers,
                        }),
                        REQUEST_TIMEOUT,
                    )
                    .map(|_| ())
            }
            (AskKind::Questions(_), _) => self
                .host
                .request(
                    "userInput/cancel",
                    json!({
                        "commandId": command_id(),
                        "sessionId": session,
                        "userInputId": ask.token.get("userInputId").cloned().unwrap_or(Value::Null),
                        "reason": "nobody answered",
                    }),
                    REQUEST_TIMEOUT,
                )
                .map(|_| ()),
            // An approval that offers no way to say no cannot be left open:
            // the turn is stopped instead.
            (AskKind::Approval(_), _) => self.interrupt(),
        }
    }

    fn interrupt(&self) -> Result<(), Failure> {
        let mut params = json!({"commandId": command_id(), "sessionId": self.shared.session});
        if !self.turn.is_empty() {
            params["turnId"] = json!(self.turn);
        }
        self.host
            .request("turn/interrupt", params, Duration::from_secs(3))
            .map(|_| ())
    }

    fn steer(&self, message: &str) -> Result<(), Failure> {
        self.host
            .request(
                "turn/steer",
                json!({
                    "commandId": command_id(),
                    "sessionId": self.shared.session,
                    "expectedTurnId": self.turn,
                    "input": [{"type": "text", "text": message}],
                }),
                REQUEST_TIMEOUT,
            )
            .map(|_| ())
    }
}

/// `(usedTokens, windowTokens)` from a `session/contextUsage` notification
/// or snapshot `contextUsage` block, supporting both flat MSP payloads and
/// nested `contextUsage`/`usage` wrappers.
fn context_usage_fields(value: &Value) -> (Option<u64>, Option<u64>) {
    let sources = [Some(value), value.get("contextUsage"), value.get("usage")];
    let used = sources
        .into_iter()
        .flatten()
        .find_map(|counts| counts.get("usedTokens").and_then(Value::as_u64));
    let window = sources
        .into_iter()
        .flatten()
        .find_map(|counts| counts.get("windowTokens").and_then(Value::as_u64))
        .filter(|tokens| *tokens > 0);
    (used, window)
}

fn has_context_pressure(value: &Value) -> bool {
    [Some(value), value.get("contextUsage"), value.get("usage")]
        .into_iter()
        .flatten()
        .any(|counts| counts.get("pressure").is_some())
}

/// Per-completion counted-once usage from a `session/tokenUsage` notification
/// (tdd SS4.6.5). Never reads `cumulative`, which tracks session-lifetime sum.
fn parse_token_usage(params: &Value) -> llm::Usage {
    let raw = params.get("usage");
    let count = |name: &str| {
        raw.and_then(|usage| usage.get(name))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let output = count("outputTokens");
    let prompt = params
        .get("promptTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| count("inputTokens"));
    let total = params
        .get("totalTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt.saturating_add(output));
    let cache_read = raw
        .and_then(|usage| usage.get("cacheReadTokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| count("cachedTokens"));
    let cache_write = count("cacheWriteTokens");
    llm::Usage {
        input: prompt,
        output,
        cache_read,
        cache_write,
        reasoning: Some(count("reasoningTokens")).filter(|tokens| *tokens > 0),
        total_tokens: total,
        ..llm::Usage::default()
    }
}

/// Session-lifetime cumulative token counts from `session/tokenUsage.cumulative`,
/// kept strictly distinct from per-completion usage and active context occupancy.
fn parse_cumulative_tokens(params: &Value) -> Option<SessionTokens> {
    let raw = params.get("cumulative")?;
    let count = |name: &str| raw.get(name).and_then(Value::as_u64).unwrap_or(0);
    let input = count("inputTokens");
    let output = count("outputTokens");
    let reasoning = count("reasoningTokens");
    let cache_read = raw
        .get("cacheReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| count("cachedTokens"));
    let cache_write = count("cacheWriteTokens");
    let total = count("totalTokens");
    let tokens = SessionTokens {
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
        total,
    };
    (!tokens.is_empty()).then_some(tokens)
}

/// Parses Muse Code's official `usage/read` response or `usage/changed`
/// notification into an [`AllowanceSnapshot`]. Returns `None` if no official
/// allowance windows are reported (e.g. pay-as-you-go API key).
fn parse_muse_usage(value: &Value, now_ms: i64) -> Option<AllowanceSnapshot> {
    let usage = value.get("usage").unwrap_or(value);
    if !usage.is_object() {
        return None;
    }
    let parse_window_obj =
        |block: &Value, label: &str, pool: Option<String>| -> Option<AllowanceWindow> {
            if !block.is_object() {
                return None;
            }
            let reset_val = block.get("resetsAtMs").or_else(|| block.get("resetsAt"));
            let resets_at =
                reset_val.and_then(|v| AllowanceSnapshot::format_reset_value(v, now_ms));
            let resets_at_ms = reset_val.and_then(AllowanceSnapshot::parse_reset_ms);
            let rate_limited = block
                .get("exhausted")
                .or_else(|| block.get("rateLimited"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(used) = block.get("usedPercent").and_then(Value::as_f64) {
                return Some(
                    AllowanceWindow::from_used_percent(
                        label,
                        used,
                        resets_at,
                        rate_limited || used >= 100.0,
                    )
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool),
                );
            }
            if let Some(rem) = block.get("remainingPercent").and_then(Value::as_f64) {
                return Some(
                    AllowanceWindow::from_remaining_percent(
                        label,
                        rem,
                        resets_at,
                        rate_limited || rem <= 0.0,
                    )
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool),
                );
            }
            None
        };
    let mut windows = Vec::new();
    if let Some(block) = usage.get("window")
        && let Some(w) = parse_window_obj(block, "window", None)
    {
        windows.push(w);
    }
    if let Some(block) = usage.get("weekly")
        && let Some(w) = parse_window_obj(block, "weekly", None)
    {
        windows.push(w);
    }
    // Preserve optional model-specific quota pools when officially reported
    // (either as an object keyed by model name or an array of pool objects).
    if let Some(models_val) = usage.get("modelQuotas").or_else(|| usage.get("models")) {
        if let Some(models) = models_val.as_object() {
            for (model_key, model_usage) in models {
                if let Some(block) = model_usage.get("window")
                    && let Some(w) = parse_window_obj(block, "window", Some(model_key.clone()))
                {
                    windows.push(w);
                }
                if let Some(block) = model_usage.get("weekly")
                    && let Some(w) = parse_window_obj(block, "weekly", Some(model_key.clone()))
                {
                    windows.push(w);
                }
                if model_usage.get("window").is_none()
                    && model_usage.get("weekly").is_none()
                    && let Some(w) =
                        parse_window_obj(model_usage, "window", Some(model_key.clone()))
                {
                    windows.push(w);
                }
            }
        } else if let Some(items) = models_val.as_array() {
            for item in items {
                let pool = item
                    .get("pool")
                    .or_else(|| item.get("model"))
                    .or_else(|| item.get("modelId"))
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let label = item
                    .get("label")
                    .or_else(|| item.get("windowType"))
                    .and_then(Value::as_str)
                    .unwrap_or("window");
                if let Some(block) = item.get("window")
                    && let Some(w) = parse_window_obj(block, "window", pool.clone())
                {
                    windows.push(w);
                }
                if let Some(block) = item.get("weekly")
                    && let Some(w) = parse_window_obj(block, "weekly", pool.clone())
                {
                    windows.push(w);
                }
                if item.get("window").is_none()
                    && item.get("weekly").is_none()
                    && let Some(w) = parse_window_obj(item, label, pool)
                {
                    windows.push(w);
                }
            }
        }
    }
    if windows.is_empty() {
        return None;
    }
    let tier = text(Some(usage), "tier");
    let account_id = text(Some(usage), "accountId");
    let auth_scope = if !account_id.is_empty() {
        format!("agent-signin:{account_id}")
    } else if tier.is_empty() {
        "agent-signin".to_owned()
    } else {
        format!("agent-signin:{tier}")
    };
    Some(AllowanceSnapshot {
        provider: PROVIDER_ID.to_owned(),
        auth_scope,
        kind: AllowanceKind::Reported,
        plan_label: (!tier.is_empty()).then_some(tier),
        windows,
        note: None,
        fetched_at_ms: now_ms,
        stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
    })
}

fn record_muse_quota_error(slot: &Arc<AllowanceSlot>, quota: &Value, now_ms: i64) {
    let label = match text(Some(quota), "limitKind").as_str() {
        "" => "window".to_owned(),
        other => other.to_owned(),
    };
    let reset_val = quota.get("resetsAtMs").or_else(|| quota.get("resetsAt"));
    let resets_at = reset_val.and_then(|v| AllowanceSnapshot::format_reset_value(v, now_ms));
    let resets_at_ms = reset_val.and_then(AllowanceSnapshot::parse_reset_ms);
    let pool = {
        let model = text(Some(quota), "modelId");
        (!model.is_empty()).then_some(model)
    };
    slot.update(|guard| {
        let snapshot = guard.get_or_insert_with(|| AllowanceSnapshot {
            provider: PROVIDER_ID.to_owned(),
            auth_scope: "agent-signin".to_owned(),
            kind: AllowanceKind::Reported,
            plan_label: None,
            windows: Vec::new(),
            note: Some("usage limit reached".to_owned()),
            fetched_at_ms: now_ms,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        });
        snapshot.fetched_at_ms = now_ms;
        snapshot.note = Some("usage limit reached".to_owned());
        if let Some(existing) = snapshot
            .windows
            .iter_mut()
            .find(|w| w.label == label && w.pool == pool)
        {
            existing.rate_limited = true;
            existing.used_percent = Some(100.0);
            existing.remaining_percent = Some(0.0);
            if resets_at.is_some() {
                existing.resets_at = resets_at.clone();
            }
            if resets_at_ms.is_some() {
                existing.resets_at_ms = resets_at_ms;
            }
        } else {
            snapshot.windows.push(
                AllowanceWindow::from_used_percent(label.clone(), 100.0, resets_at.clone(), true)
                    .with_resets_at_ms(resets_at_ms)
                    .with_pool(pool.clone()),
            );
        }
    });
}

/// Fallback usage from `turn/completed.usage` when a host sent neither
/// `session/tokenUsage` nor `session/contextUsage` nor a compaction item.
fn parse_turn_usage(params: &Value) -> llm::Usage {
    let count = |name: &str| {
        params
            .get("usage")
            .and_then(|usage| usage.get(name))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let input = count("inputTokens");
    let output = count("outputTokens");
    let cached = count("cachedTokens");
    llm::Usage {
        input,
        output,
        cache_read: cached,
        reasoning: Some(count("reasoningTokens")).filter(|tokens| *tokens > 0),
        total_tokens: input.saturating_add(output),
        ..llm::Usage::default()
    }
}

fn format_grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn compaction_token_detail(before: Option<u64>, after: Option<u64>) -> String {
    match (before, after) {
        (Some(before), Some(after)) => {
            format!(
                " ({} → {} tokens)",
                format_grouped(before),
                format_grouped(after)
            )
        }
        (None, Some(after)) => format!(" (now {} tokens)", format_grouped(after)),
        (Some(before), None) => format!(" (from {} tokens)", format_grouped(before)),
        (None, None) => String::new(),
    }
}

fn compaction_notice(
    origin: CompactionOrigin,
    outcome: &str,
    reason: &str,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
) -> Option<String> {
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    };
    match outcome {
        "failed" => Some(match origin {
            CompactionOrigin::GoshCoder => {
                format!("Muse Code could not compact its context at GoshCoder's request{why}.")
            }
            CompactionOrigin::Automatic => {
                format!("Muse Code's automatic compaction failed{why}.")
            }
            CompactionOrigin::ExternalManual => {
                format!("Muse Code's manual compaction failed{why}.")
            }
        }),
        "cancelled" => Some(match origin {
            CompactionOrigin::GoshCoder => {
                format!("Muse Code cancelled the compaction requested by GoshCoder{why}.")
            }
            CompactionOrigin::Automatic => {
                format!("Muse Code's automatic compaction was cancelled{why}.")
            }
            CompactionOrigin::ExternalManual => {
                format!("Muse Code's manual compaction was cancelled{why}.")
            }
        }),
        "noop" => match origin {
            CompactionOrigin::GoshCoder => Some(format!(
                "Muse Code had nothing to compact at GoshCoder's request{why}."
            )),
            CompactionOrigin::Automatic | CompactionOrigin::ExternalManual => None,
        },
        _ => {
            let detail = compaction_token_detail(tokens_before, tokens_after);
            Some(match origin {
                CompactionOrigin::GoshCoder => {
                    format!("Muse Code compacted its context at GoshCoder's request{detail}.")
                }
                CompactionOrigin::Automatic => {
                    format!("Muse Code automatically compacted its context{detail}.")
                }
                CompactionOrigin::ExternalManual => {
                    format!("Muse Code compacted its context (manual, outside GoshCoder){detail}.")
                }
            })
        }
    }
}

/// `model/list`'s answer as `(id, label)`.
fn listed_models(listed: &Value) -> Vec<(String, String)> {
    listed
        .get("models")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .map(|model| {
                    (
                        text(Some(model), "modelId"),
                        text(Some(model), "displayLabel"),
                    )
                })
                .filter(|(id, _)| !id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn answer_value(answer: &Answer) -> Value {
    let mut value = json!({"questionId": answer.question});
    match answer.selected.as_slice() {
        [] => value["freeText"] = json!(clip_chars(&answer.text, 500)),
        [one] => value["selectedLabel"] = json!(one),
        several => value["selectedLabels"] = json!(several),
    }
    value
}

fn clip_chars(words: &str, limit: usize) -> String {
    words.chars().take(limit).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    /// A call Muse Code moved to the background ends its part in the turn
    /// there, marked as still running. How the command itself ended is
    /// passed on whenever it comes: in the turn that is open, or, when none
    /// is, kept until it is asked for. Before this, such an end was thrown
    /// away: the call had already been marked finished, and between turns
    /// nobody was listening at all.
    #[test]
    fn a_call_moved_to_the_background_is_followed_to_its_end() {
        let shared = Shared {
            session: "sess".to_owned(),
            requested_key: crate::agents::DEFAULT_MODEL.to_owned(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext::default()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            left: Mutex::new(Left::default()),
        };
        let listen = || {
            let (sender, receiver) = mpsc::channel();
            *lock(&shared.fold) = Fold {
                events: Some(sender),
                ..Fold::default()
            };
            receiver
        };
        let call = |item: &str, provider: &str, status: &str, more: Value| {
            let mut fields = json!({
                "itemId": item, "kind": "toolCall", "status": status, "tool": "shell",
                "args": "{\"command\":\"cargo test\"}", "callId": provider,
            });
            for (name, value) in more.as_object().expect("fields") {
                fields[name] = value.clone();
            }
            json!({ "item": fields })
        };

        let events = listen();
        shared.notified(
            "item/started",
            &call("i1", "call_1", "inProgress", json!({})),
        );
        shared.notified(
            "item/updated",
            &call(
                "i1",
                "call_1",
                "inProgress",
                json!({"background": true, "visibleOutput": "Compiling"}),
            ),
        );
        shared.notified("turn/completed", &json!({"terminal": "completed"}));
        let seen = events.try_iter().collect::<Vec<_>>();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(
            seen[1],
            Event::ToolFinished(ToolEnd {
                id: "i1".to_owned(),
                output: "Compiling\n(still running in the background)".to_owned(),
                background: true,
                ..ToolEnd::default()
            })
        );
        assert!(matches!(seen[2], Event::Finished(_)));

        // The turn is over and nobody listens. The command ends: kept.
        shared.notified(
            "item/completed",
            &call(
                "i1",
                "call_1",
                "completed",
                json!({"background": true, "visibleOutput": "test result: ok. 12 passed"}),
            ),
        );
        let kept = agents::BackgroundEnds::take(&shared);
        assert_eq!(
            kept,
            [ToolEnd {
                id: "i1".to_owned(),
                output: "test result: ok. 12 passed".to_owned(),
                ..ToolEnd::default()
            }]
        );
        assert!(
            agents::BackgroundEnds::take(&shared).is_empty(),
            "said once"
        );

        // Another, which ends while a later turn is open. Muse Code reports
        // it as an item of its own that names the provider's call id.
        let events = listen();
        shared.notified(
            "item/started",
            &call("i2", "call_2", "inProgress", json!({})),
        );
        shared.notified(
            "item/updated",
            &call("i2", "call_2", "inProgress", json!({"background": true})),
        );
        shared.notified("turn/completed", &json!({"terminal": "completed"}));
        drop(events);
        let events = listen();
        shared.notified(
            "item/completed",
            &json!({"item": {
                "itemId": "c9", "kind": "backgroundTerminalCompletion", "status": "completed",
                "backgroundTerminalCompletion": {
                    "toolCallId": "call_2", "command": "cargo test", "terminalStatus": "failed",
                    "exitCode": 101, "output": "test result: FAILED. 1 failed", "outputTruncated": false,
                },
            }}),
        );
        // The call's own item ending as well says nothing a second time.
        shared.notified(
            "item/completed",
            &call("i2", "call_2", "failed", json!({"background": true})),
        );
        let seen = events.try_iter().collect::<Vec<_>>();
        assert_eq!(
            seen,
            [Event::BackgroundFinished(ToolEnd {
                id: "i2".to_owned(),
                output: "test result: FAILED. 1 failed\nexit code 101".to_owned(),
                is_error: true,
                ..ToolEnd::default()
            })]
        );
        assert!(agents::BackgroundEnds::take(&shared).is_empty());

        // A call that is already over when it is first said to have been
        // in the background simply ended.
        let events = listen();
        shared.notified(
            "item/completed",
            &call(
                "i3",
                "call_3",
                "completed",
                json!({"background": true, "visibleOutput": "done"}),
            ),
        );
        let seen = events.try_iter().collect::<Vec<_>>();
        assert!(
            matches!(&seen[1], Event::ToolFinished(end) if !end.background && end.output == "done"),
            "{seen:?}"
        );
    }

    /// A host in memory: it records every frame the client sends and
    /// answers through `respond`, which may send any number of frames.
    struct FakeHost {
        seen: Arc<Mutex<Vec<Value>>>,
        launcher: Launcher,
    }

    type Send = Arc<dyn Fn(Value) + std::marker::Send + Sync>;
    type Respond = Arc<dyn Fn(&Value, &Send) + std::marker::Send + Sync>;

    fn host(respond: Respond) -> FakeHost {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let launcher: Launcher = Arc::new(move || {
            let (client_reads, host_writes) = std::io::pipe().expect("pipe");
            let (host_reads, client_writes) = std::io::pipe().expect("pipe");
            let host_writes = Arc::new(Mutex::new(host_writes));
            let send: Send = Arc::new(move |mut frame: Value| {
                frame["jsonrpc"] = json!("2.0");
                let mut writer = lock(&host_writes);
                let _ = writeln!(writer, "{frame}");
                let _ = writer.flush();
            });
            let record = Arc::clone(&record);
            let respond = Arc::clone(&respond);
            thread::spawn(move || {
                for line in BufReader::new(host_reads).lines().map_while(Result::ok) {
                    let frame = serde_json::from_str::<Value>(&line).expect("a JSON frame");
                    lock(&record).push(frame.clone());
                    // The parts every conversation needs.
                    match frame.get("method").and_then(Value::as_str) {
                        Some("initialize") => send(json!({
                            "id": frame["id"],
                            "result": {"serverInfo": {"name": "host", "version": "0"}}
                        })),
                        Some(
                            "session/leave" | "turn/interrupt" | "turn/steer" | "approval/decide"
                            | "userInput/answer" | "userInput/cancel",
                        ) => {
                            send(json!({"id": frame["id"], "result": {"status": "accepted"}}));
                        }
                        _ => {}
                    }
                    respond(&frame, &send);
                }
            });
            Ok(Wire {
                input: Box::new(client_writes),
                output: Box::new(client_reads),
                errors: None,
                child: None,
            })
        });
        FakeHost { seen, launcher }
    }

    impl FakeHost {
        fn frames(&self, method: &str) -> Vec<Value> {
            lock(&self.seen)
                .iter()
                .filter(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
                .cloned()
                .collect()
        }

        /// Waits for the client to have sent `method`.
        fn await_frame(&self, method: &str) -> Value {
            for _ in 0..400 {
                if let Some(frame) = self.frames(method).pop() {
                    return frame;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("the client never sent {method}");
        }
    }

    /// Answers session and turn starts, then plays `turn` for each turn.
    fn playing(turn: impl Fn(&str, &Send) + std::marker::Send + Sync + 'static) -> Respond {
        Arc::new(
            move |frame, send| match frame.get("method").and_then(Value::as_str) {
                Some("session/start" | "session/resume") => {
                    let session = frame["params"]
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("sess-1");
                    send(json!({"id": frame["id"], "result": {"session": {"sessionId": session}}}));
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    let text = frame["params"]["input"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    turn(&text, send);
                }
                _ => {}
            },
        )
    }

    fn notify(send: &Send, method: &str, params: Value) {
        let mut params = params;
        params["sessionId"] = json!("sess-1");
        send(json!({"method": method, "params": params}));
    }

    fn completed(send: &Send) {
        notify(
            send,
            "turn/completed",
            json!({"turnId": "turn-1", "terminal": "completed",
                   "usage": {"inputTokens": 100, "outputTokens": 20, "cachedTokens": 60, "reasoningTokens": 5}}),
        );
    }

    fn spec(role: Role) -> Spec {
        Spec {
            cwd: PathBuf::from("/work/project"),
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
        let mut all = Vec::new();
        while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
            let last = matches!(event, Event::Finished(_));
            all.push(event);
            if last {
                break;
            }
        }
        all
    }

    #[test]
    fn a_turn_is_started_as_goshcoder_and_read_back_as_events() {
        let host = host(playing(|_, send| {
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "r1", "kind": "reasoning", "status": "inProgress"}}),
            );
            notify(
                send,
                "item/delta",
                json!({"itemId": "r1", "field": "summary.0", "delta": "Looking."}),
            );
            notify(
                send,
                "item/completed",
                json!({"item": {"itemId": "r1", "kind": "reasoning", "status": "completed", "summary": ["Looking."]}}),
            );
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "m1", "kind": "agentMessage", "status": "inProgress"}}),
            );
            notify(send, "item/delta", json!({"itemId": "m1", "delta": "Hel"}));
            notify(
                send,
                "item/delta",
                json!({"itemId": "m1", "field": "text", "delta": "lo"}),
            );
            // The completed item is the authority: what the deltas missed.
            notify(
                send,
                "item/completed",
                json!({"item": {"itemId": "m1", "kind": "agentMessage", "status": "completed", "text": "Hello!"}}),
            );
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "t1", "kind": "toolCall", "status": "inProgress",
                "tool": "shell", "args": "{\"command\":\"ls -la\"}", "bashTitle": "List files"}}),
            );
            notify(
                send,
                "item/delta",
                json!({"itemId": "t1", "field": "output", "delta": "a.txt\n"}),
            );
            notify(
                send,
                "item/completed",
                json!({"item": {"itemId": "t1", "kind": "toolCall", "status": "completed",
                "tool": "shell", "args": "{\"command\":\"ls -la\"}", "visibleOutput": "a.txt\nb.txt"}}),
            );
            notify(
                send,
                "item/completed",
                json!({"item": {"itemId": "t2", "kind": "toolCall", "status": "failed",
                "tool": "write_file", "args": "{\"path\":\"x\"}", "failureReason": "disk full"}}),
            );
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "m2", "kind": "agentMessage", "status": "inProgress"}}),
            );
            notify(
                send,
                "item/completed",
                json!({"item": {"itemId": "m2", "kind": "agentMessage", "status": "completed", "text": "Done."}}),
            );
            completed(send);
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        assert_eq!(session.id(), "sess-1");
        let running = session.send("list the files", "high").expect("turn");
        let events = collect(&running.events);

        // What GoshCoder said about itself, and nothing that is a secret.
        let hello = &host.frames("initialize")[0];
        assert_eq!(hello["jsonrpc"], "2.0");
        assert_eq!(hello["params"]["clientInfo"]["name"], "goshcoder");
        assert_eq!(hello["params"]["clientInfo"]["title"], "GoshCoder");
        assert_eq!(host.frames("initialized").len(), 1);
        let start = &host.frames("session/start")[0]["params"];
        assert_eq!(start["workspaceRoot"], "/work/project");
        assert!(start.get("approvalMode").is_none(), "the agent's own mode");
        assert!(start.get("modelId").is_none(), "the agent's own default");
        assert!(uuid::Uuid::parse_str(start["commandId"].as_str().expect("id")).is_ok());
        let turn = &host.frames("turn/start")[0]["params"];
        assert_eq!(turn["sessionId"], "sess-1");
        assert_eq!(
            turn["input"],
            json!([{"type": "text", "text": "list the files"}])
        );
        assert_eq!(turn["reasoningEffort"], "high");
        let everything = lock(&host.seen)
            .iter()
            .map(Value::to_string)
            .collect::<String>()
            .to_lowercase();
        for secret in ["token", "api_key", "apikey", "authorization", "password"] {
            assert!(!everything.contains(secret), "{secret} in {everything}");
        }

        let shell = ToolStart {
            id: "t1".to_owned(),
            name: "shell".to_owned(),
            arguments: BTreeMap::from([("command".to_owned(), json!("ls -la"))]),
            activity: agents::Activity::Shell {
                command: "ls -la".to_owned(),
            },
            label: "List files".to_owned(),
        };
        assert_eq!(
            events[..8],
            [
                Event::Thinking("Looking.".to_owned()),
                Event::Text("Hel".to_owned()),
                Event::Text("lo".to_owned()),
                Event::Text("!".to_owned()),
                Event::ToolStarted(shell),
                Event::ToolOutput {
                    id: "t1".to_owned(),
                    delta: "a.txt\n".to_owned()
                },
                Event::ToolFinished(ToolEnd {
                    id: "t1".to_owned(),
                    output: "a.txt\nb.txt".to_owned(),
                    is_error: false,
                    diff: String::new(),
                    background: false,
                }),
                // A call first heard of when it ended is still a whole call.
                Event::ToolStarted(ToolStart {
                    id: "t2".to_owned(),
                    name: "write_file".to_owned(),
                    arguments: BTreeMap::from([("path".to_owned(), json!("x"))]),
                    activity: agents::Activity::Write {
                        path: "x".to_owned()
                    },
                    label: String::new(),
                }),
            ]
        );
        assert_eq!(
            events[8],
            Event::ToolFinished(ToolEnd {
                id: "t2".to_owned(),
                output: "disk full".to_owned(),
                is_error: true,
                diff: String::new(),
                background: false,
            })
        );
        // A second message starts a new paragraph.
        assert_eq!(events[9], Event::Text("\n\nDone.".to_owned()));
        let Event::Finished(finish) = &events[10] else {
            panic!("{:?}", events[10]);
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        assert_eq!(
            (
                finish.usage.input,
                finish.usage.output,
                finish.usage.cache_read
            ),
            (100, 20, 60)
        );
    }

    #[test]
    fn approvals_and_questions_are_asked_once_and_answered_as_the_protocol_wants() {
        let host = host(playing(|_, send| {
            let request = json!({
                "sessionId": "sess-1", "approvalId": "ap-1", "itemId": "t1", "toolName": "shell",
                "rawArgs": "{}", "turnId": "turn-1",
                "currentRequirementId": {"approvalId": "ap-1", "sourceIndex": 1},
                "subject": {"kind": "shell", "command": "cat a | rm -rf build",
                    "stages": [
                        {"argv": ["cat", "a"], "totalStages": 2, "requirementId": {"approvalId": "ap-1", "sourceIndex": 0}},
                        {"argv": ["rm", "-rf", "build"], "totalStages": 2, "requirementId": {"approvalId": "ap-1", "sourceIndex": 1}}
                    ]},
                "availableChoices": [
                    {"choiceId": "c-yes", "decision": "approved", "label": "Allow once", "scope": "once"},
                    {"choiceId": "c-always", "decision": "approvedPolicyAmendment", "label": "Always allow",
                     "scope": "localPersistent", "rulePreview": "rm -rf build in this workspace"},
                    {"choiceId": "c-no", "decision": "denied", "label": "Reject", "scope": "once", "acceptsFeedback": true}
                ]
            });
            // Sent as a request and again as a view event.
            send(json!({"id": "srv-1", "method": "approval/request", "params": request}));
            send(json!({"method": "approval/requested", "params": request}));
            send(
                json!({"id": "srv-2", "method": "userInput/request", "params": {
                    "sessionId": "sess-1", "userInputId": "in-1", "itemId": "t2", "toolName": "ask", "turnId": "turn-1",
                    "questions": [{"id": "q1", "header": "Scope", "question": "Which part?",
                        "options": [{"label": "tests", "description": "only the tests"}, {"label": "all"}],
                        "selection": {"mode": "multiple"}}]
                }}),
            );
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let running = session.send("clean up", "").expect("turn");
        assert!(
            host.frames("turn/start")[0]["params"]
                .get("reasoningEffort")
                .is_none()
        );

        let Event::Asked(approval) = running.events.recv().expect("approval") else {
            panic!("an approval");
        };
        assert_eq!(approval.title, "Run this command? (part 2 of 2)");
        assert_eq!(approval.detail, "rm -rf build\n\nin: cat a | rm -rf build");
        assert_eq!(approval.tool.as_deref(), Some("t1"));
        let AskKind::Approval(choices) = &approval.kind else {
            panic!("choices");
        };
        assert_eq!(
            choices
                .iter()
                .map(|choice| (choice.label.as_str(), choice.allows, choice.takes_feedback))
                .collect::<Vec<_>>(),
            [
                ("Allow once", true, false),
                ("Always allow", true, false),
                ("Reject", false, true)
            ]
        );
        assert_eq!(choices[1].note, "rm -rf build in this workspace");
        // The duplicate was dropped: the next thing asked is the question.
        let Event::Asked(question) = running.events.recv().expect("question") else {
            panic!("a question");
        };
        let AskKind::Questions(questions) = &question.kind else {
            panic!("questions");
        };
        assert_eq!(questions[0].text, "Which part?");
        assert!(questions[0].multiple);
        assert_eq!(
            questions[0].options[0],
            ("tests".to_owned(), "only the tests".to_owned())
        );

        // Both requests were acknowledged as shown, which decides nothing.
        let receipts = || {
            lock(&host.seen)
                .iter()
                .filter(|frame| frame.get("method").is_none())
                .cloned()
                .collect::<Vec<_>>()
        };
        // The host reads them on its own thread.
        for _ in 0..400 {
            if receipts().len() == 2 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let receipts = receipts();
        assert_eq!(receipts.len(), 2);
        assert_eq!(
            receipts[0],
            json!({"jsonrpc": "2.0", "id": "srv-1", "result": {}})
        );

        running
            .control
            .reply(
                &approval,
                &Reply::Choice {
                    id: "c-no".to_owned(),
                    feedback: "leave build alone".to_owned(),
                },
            )
            .expect("decided");
        let decision = &host.await_frame("approval/decide")["params"];
        assert_eq!(decision["approvalId"], "ap-1");
        assert_eq!(decision["choiceId"], "c-no");
        assert_eq!(decision["feedback"], "leave build alone");
        assert_eq!(
            decision["requirementId"],
            json!({"approvalId": "ap-1", "sourceIndex": 1})
        );
        assert_eq!(decision["sessionId"], "sess-1");

        running
            .control
            .reply(
                &question,
                &Reply::Answers(vec![Answer {
                    question: "q1".to_owned(),
                    selected: vec!["tests".to_owned(), "all".to_owned()],
                    text: String::new(),
                }]),
            )
            .expect("answered");
        let answer = &host.await_frame("userInput/answer")["params"];
        assert_eq!(answer["userInputId"], "in-1");
        assert_eq!(
            answer["answers"],
            json!([{"questionId": "q1", "selectedLabels": ["tests", "all"]}])
        );
        // One choice and free text have their own members.
        assert_eq!(
            answer_value(&Answer {
                question: "q".to_owned(),
                selected: vec!["tests".to_owned()],
                text: String::new()
            }),
            json!({"questionId": "q", "selectedLabel": "tests"})
        );
        assert_eq!(
            answer_value(&Answer {
                question: "q".to_owned(),
                selected: Vec::new(),
                text: "my own".to_owned()
            }),
            json!({"questionId": "q", "freeText": "my own"})
        );
        // Nobody answered: the question is withdrawn, not left open.
        running
            .control
            .reply(&question, &Reply::Dismissed)
            .expect("cancelled");
        assert_eq!(
            host.await_frame("userInput/cancel")["params"]["userInputId"],
            "in-1"
        );

        running.control.interrupt().expect("interrupt");
        let interrupt = &host.await_frame("turn/interrupt")["params"];
        assert_eq!(interrupt["turnId"], "turn-1");
        running.control.steer("only src").expect("steer");
        let steer = &host.await_frame("turn/steer")["params"];
        assert_eq!(steer["expectedTurnId"], "turn-1");
        assert_eq!(steer["input"][0]["text"], "only src");
    }

    #[test]
    fn running_without_asking_is_muse_codes_unrestricted_profile() {
        // A host that gives the profile.
        let gives = host(playing(|_, send| completed(send)));
        let driver = MuseDriver::with_launcher(Arc::clone(&gives.launcher));
        let mut session = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("session");
        let start = &gives.frames("session/start")[0]["params"];
        assert_eq!(start["permissionProfile"], ":unrestricted");
        assert!(start.get("approvalMode").is_none());
        let events = collect(&session.send("go", "").expect("turn").events);
        assert!(!events.iter().any(|event| matches!(event, Event::Notice(_))));
        // Asking is Muse Code's own configuration: nothing is picked.
        driver.open(&spec(Role::Coding)).expect("session");
        let plain = &gives.frames("session/start")[1]["params"];
        assert!(plain.get("permissionProfile").is_none() && plain.get("approvalMode").is_none());
        // Planning the work is read-only, as a consultation is.
        driver
            .open(&Spec {
                permissions: Permissions::ReadOnly,
                ..spec(Role::Coding)
            })
            .expect("session");
        let planning = &gives.frames("session/start")[2]["params"];
        assert_eq!(planning["permissionProfile"], ":read-only");
        assert_eq!(planning["approvalMode"], "denyUnmatched");
        // Muse Code fixes a session's profile when the session starts, so
        // a change of mind is another session.
        assert!(
            !session
                .set_permissions(Permissions::Ask)
                .expect("an answer")
        );

        // A host that will not: approvals are switched off instead, its
        // sandbox stays, and the user is told which they got.
        let refuses = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") if frame["params"].get("permissionProfile").is_some() => {
                    send(json!({"id": frame["id"], "error": {"code": -32030,
                        "message": "the host policy excludes that profile",
                        "data": {"kind": "commandRejected", "reason": "permission_profile_unavailable"}}}));
                }
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1"}}}),
                    );
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    completed(send);
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&refuses.launcher));
        let mut session = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("session");
        let starts = refuses.frames("session/start");
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[1]["params"]["approvalMode"], "allowAll");
        assert!(starts[1]["params"].get("permissionProfile").is_none());
        let events = collect(&session.send("go", "").expect("turn").events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Notice(notice)
                if notice.contains("Unrestricted profile") && notice.contains("sandbox still on"))),
            "{events:?}"
        );
    }

    /// A session's effective context window and occupancy come from live MSP
    /// `session/contextUsage` server notifications (never a client RPC call),
    /// and carry forward into subsequent turns.
    #[test]
    fn session_context_usage_notifications_update_window_and_occupancy() {
        let host = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1"}}}),
                    );
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    if frame["params"]["input"][0]["text"] == "work" {
                        notify(
                            send,
                            "session/contextUsage",
                            json!({
                                "usedTokens": 5_000,
                                "windowTokens": 1_007_997,
                                "pressure": "normal",
                            }),
                        );
                    } else {
                        completed(send);
                    }
                }
                Some("turn/interrupt") => notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "cancelled"}),
                ),
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let live = session.live_context().expect("live context");
        let running = session.send("work", "").expect("turn");
        // The server notification arrives while the turn is under way.
        let heard = running
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("an event");
        assert_eq!(heard, Event::Window(1_007_997));
        assert_eq!(
            live.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(5_000),
                window: Some(1_007_997),
            }
        );
        // Must NEVER issue a client-to-server `session/contextUsage` RPC.
        assert!(host.frames("session/contextUsage").is_empty());
        running.control.interrupt().expect("asked to stop");
        collect(&running.events);

        // Remembered effective window and occupancy are replayed on the next turn.
        let events = collect(&session.send("again", "").expect("turn").events);
        assert_eq!(events.first(), Some(&Event::Window(1_007_997)));
        assert!(matches!(events.last(), Some(Event::Finished(_))));
        assert!(host.frames("session/contextUsage").is_empty());

        // Nested and edge payloads.
        assert_eq!(
            context_usage_fields(&json!({"usage": {"windowTokens": 200_000, "usedTokens": 0}})),
            (Some(0), Some(200_000))
        );
        assert_eq!(
            context_usage_fields(&json!({"windowTokens": 0})),
            (None, None)
        );
        assert_eq!(context_usage_fields(&json!({})), (None, None));
    }

    /// A turn's input is parts: the words, then each picture as an `image`
    /// part with its base64 and media type.
    #[test]
    fn pictures_go_as_image_parts_after_the_words() {
        let host = host(playing(|_, send| completed(send)));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        assert!(session.takes_images());
        let picture = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/webp".to_owned(),
        };
        collect(
            &session
                .send_with("what is this?", std::slice::from_ref(&picture), "")
                .expect("turn")
                .events,
        );
        collect(&session.send_with("", &[picture], "").expect("turn").events);
        let part = json!({"type": "image", "mediaType": "image/webp", "base64Data": "AAAA"});
        let turns = host.frames("turn/start");
        assert_eq!(
            turns[0]["params"]["input"],
            json!([{"type": "text", "text": "what is this?"}, part])
        );
        assert_eq!(turns[1]["params"]["input"], json!([part]));
    }

    #[test]
    fn muse_code_compacts_its_own_context_when_asked_and_says_when_it_does() {
        let host = host(Arc::new(|frame, send| {
            playing(|_, send| {
                // It compacts on its own in the middle of a turn.
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"itemId": "c0", "kind": "compaction",
                    "status": "completed", "outcome": "compacted", "trigger": "auto"}}),
                );
                completed(send);
            })(frame, send);
            if frame.get("method").and_then(Value::as_str) == Some("session/compact") {
                send(
                    json!({"id": frame["id"], "result": {"commandId": frame["params"]["commandId"], "status": "accepted"}}),
                );
                notify(
                    send,
                    "item/started",
                    json!({"item": {"itemId": "c1", "kind": "compaction",
                    "status": "inProgress", "trigger": "manual"}}),
                );
                notify(
                    send,
                    "item/completed",
                    json!({"item": {"itemId": "c1", "kind": "compaction",
                    "status": "completed", "outcome": "compacted", "trigger": "manual"}}),
                );
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let events = collect(&session.send("work", "").expect("turn").events);
        assert!(events.contains(&Event::Notice(
            "Muse Code automatically compacted its context.".to_owned()
        )));
        // Asked for: the compaction is the whole of what runs, and its end.
        let running = session.compact("").expect("asked").expect("it can");
        let events = collect(&running.events);
        assert_eq!(
            host.frames("session/compact")[0]["params"]["sessionId"],
            "sess-1"
        );
        assert!(events.contains(&Event::Notice(
            "Muse Code compacted its context at GoshCoder's request.".to_owned()
        )));
        assert!(matches!(
            events.last(),
            Some(Event::Finished(Finish {
                outcome: Outcome::Completed,
                ..
            }))
        ));
    }

    #[test]
    fn a_consultation_is_opened_read_only_and_given_its_role() {
        // A host that has no read-only profile: the mode still applies.
        let host = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") if frame["params"].get("permissionProfile").is_some() => {
                    send(
                        json!({"id": frame["id"], "error": {"code": -32030, "message": "rejected",
                        "data": {"kind": "commandRejected", "reason": "permission_profile_unknown"}}}),
                    );
                }
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1"}}}),
                    );
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    completed(send);
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver
            .open(&Spec {
                instructions: "You are an independent reviewer.".to_owned(),
                model: "muse-spark-1.3".to_owned(),
                ..spec(Role::Consult)
            })
            .expect("session");
        let starts = host.frames("session/start");
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0]["params"]["permissionProfile"], ":read-only");
        for start in &starts {
            assert_eq!(start["params"]["approvalMode"], "denyUnmatched");
            assert_eq!(start["params"]["modelId"], "muse-spark-1.3");
        }
        assert_ne!(
            starts[0]["params"]["commandId"], starts[1]["params"]["commandId"],
            "a new command, not a replay of the refused one"
        );
        let running = session.send("Is this plan sound?", "high").expect("turn");
        collect(&running.events);
        let text = host.frames("turn/start")[0]["params"]["input"][0]["text"]
            .as_str()
            .expect("text")
            .to_owned();
        assert!(
            text.starts_with("You are an independent reviewer."),
            "{text}"
        );
        assert!(text.contains("you only read and answer"), "{text}");
        assert!(text.ends_with("Is this plan sound?"), "{text}");
        // The role is given once.
        let again = session.send("And this?", "").expect("turn");
        collect(&again.events);
        assert_eq!(
            host.frames("turn/start")[1]["params"]["input"][0]["text"],
            "And this?"
        );
    }

    #[test]
    fn a_session_is_continued_by_its_id() {
        let host = host(playing(|_, send| completed(send)));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let session = driver
            .open(&Spec {
                resume: Some("sess-9".to_owned()),
                ..spec(Role::Coding)
            })
            .expect("session");
        assert_eq!(session.id(), "sess-9");
        let resume = &host.frames("session/resume")[0]["params"];
        assert_eq!(resume["sessionId"], "sess-9");
        assert_eq!(resume["excludeItems"], true);
        assert!(resume.get("workspaceRoot").is_none());
        assert!(host.frames("session/start").is_empty());
    }

    #[test]
    fn failures_say_what_to_do_and_a_lost_host_ends_the_turn() {
        let host = host(playing(|text, send| {
            if text.contains("signed out") {
                notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "failed",
                    "error": {"kind": "authRequired", "message": "sign in", "retryable": false}}),
                );
            } else if text.contains("quota") {
                notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "failed",
                    "error": {"kind": "modelError", "message": "limit reached", "retryable": false,
                        "quota": {"limitKind": "window", "resetsAtMs": now_millis() + 45 * 60_000}}}),
                );
            } else if text.contains("cancel") {
                notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "cancelled"}),
                );
            } else {
                notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "failed",
                    "reason": "the model refused"}),
                );
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let mut outcome = |text: &str| {
            let running = session.send(text, "").expect("turn");
            match collect(&running.events).pop() {
                Some(Event::Finished(finish)) => finish.outcome,
                other => panic!("{other:?}"),
            }
        };
        let Outcome::Failed(signed_out) = outcome("signed out") else {
            panic!("a failure");
        };
        assert_eq!(signed_out.kind, FailureKind::SignedOut);
        assert!(signed_out.message.contains("Run `muse`"), "{signed_out}");
        let Outcome::Failed(quota) = outcome("quota") else {
            panic!("a failure");
        };
        assert_eq!(quota.kind, FailureKind::Quota);
        assert!(quota.message.contains("resets in about 4"), "{quota}");
        assert!(quota.message.contains("does not switch"), "{quota}");
        assert_eq!(outcome("cancel it"), Outcome::Cancelled);
        let Outcome::Failed(other) = outcome("anything") else {
            panic!("a failure");
        };
        assert!(other.message.contains("the model refused"), "{other}");

        // A program that is not there is said plainly, before anything runs.
        let missing = MuseDriver::with_launcher(Arc::new(|| {
            spawn_host(Path::new("/nonexistent/muse-for-a-test"))
        }));
        let failure = missing
            .open(&spec(Role::Coding))
            .err()
            .expect("not installed");
        assert_eq!(failure.kind, FailureKind::NotInstalled);
        assert!(failure.message.contains("not installed"), "{failure}");

        // A host that goes away mid-turn ends the turn instead of hanging it.
        let gone = MuseDriver::with_launcher(Arc::new(|| {
            let (client_reads, host_writes) = std::io::pipe().expect("pipe");
            let (host_reads, client_writes) = std::io::pipe().expect("pipe");
            thread::spawn(move || {
                let mut host_writes = host_writes;
                for line in BufReader::new(host_reads).lines().map_while(Result::ok) {
                    let frame = serde_json::from_str::<Value>(&line).expect("frame");
                    let answer = match frame.get("method").and_then(Value::as_str) {
                        Some("initialize") => json!({}),
                        Some("session/start") => json!({"session": {"sessionId": "sess-1"}}),
                        // Acknowledges the turn and exits.
                        Some("turn/start") => json!({"turnId": "turn-1"}),
                        _ => continue,
                    };
                    let _ = writeln!(
                        host_writes,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": frame["id"], "result": answer})
                    );
                    if frame["method"] == "turn/start" {
                        return;
                    }
                }
            });
            Ok(Wire {
                input: Box::new(client_writes),
                output: Box::new(client_reads),
                errors: None,
                child: None,
            })
        }));
        let mut session = gone.open(&spec(Role::Coding)).expect("session");
        let running = session.send("hello", "").expect("turn");
        let Some(Event::Finished(finish)) = collect(&running.events).pop() else {
            panic!("the turn ended");
        };
        let Outcome::Failed(failure) = finish.outcome else {
            panic!("a failure");
        };
        assert!(failure.message.contains("stopped running"), "{failure}");
    }

    #[test]
    fn the_program_is_found_on_the_path_or_where_it_is_said_to_be() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-muse-{}-{}",
            std::process::id(),
            now_millis()
        ));
        std::fs::create_dir_all(&directory).expect("directory");
        let name = if cfg!(windows) { "muse.exe" } else { "muse" };
        let program = directory.join(name);
        std::fs::write(&program, "#!/bin/sh\n").expect("program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        }
        let path = std::env::join_paths([Path::new("/nonexistent"), directory.as_path()])
            .expect("path")
            .to_string_lossy()
            .into_owned();
        let on_path = |name: &str| (name == "PATH").then(|| path.clone());
        assert_eq!(find_binary(on_path), Some(program.clone()));
        assert!(agents::installed(PROVIDER_ID, &on_path));
        // Nothing there: not installed, and an empty PATH entry is not "here".
        let nowhere = |name: &str| (name == "PATH").then(|| "/nonexistent".to_owned());
        assert_eq!(find_binary(nowhere), None);
        assert!(!agents::installed(PROVIDER_ID, &nowhere));
        // Said outright, it is taken as given.
        let said = |name: &str| (name == BINARY_ENVIRONMENT).then(|| "/opt/muse/muse".to_owned());
        assert_eq!(find_binary(said), Some(PathBuf::from("/opt/muse/muse")));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn audit_ended_in_background_is_not_lost_when_turn_receiver_closes() {
        let shared = Shared {
            session: "s-race".to_owned(),
            requested_key: crate::agents::DEFAULT_MODEL.to_owned(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext::default()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            left: Mutex::new(Left::default()),
        };
        let (tx, rx) = mpsc::channel();
        lock(&shared.fold).events = Some(tx);
        // Simulate a turn receiver closing right as the background command ends.
        drop(rx);
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "bg-1", "kind": "toolCall", "status": "inProgress",
                             "tool": "shell", "args": "{\"command\":\"cargo test\"}"}}),
        );
        shared.notified(
            "item/updated",
            &json!({"item": {"itemId": "bg-1", "kind": "toolCall", "status": "inProgress",
                             "background": true, "callId": "call_bg1",
                             "tool": "shell", "args": "{\"command\":\"cargo test\"}"}}),
        );
        shared.notified(
            "item/completed",
            &json!({"item": {"itemId": "bg-1", "kind": "toolCall", "status": "completed",
                             "background": true, "visibleOutput": "all ok"}}),
        );
        let kept = agents::BackgroundEnds::take(&shared);
        assert_eq!(
            kept.len(),
            1,
            "background completion must fall back to BackgroundEnds when turn channel is closed"
        );
        assert_eq!(kept[0].id, "bg-1");
    }

    #[test]
    fn audit_background_terminal_completion_waits_for_terminal_state() {
        let shared = Shared {
            session: "s-term".to_owned(),
            requested_key: crate::agents::DEFAULT_MODEL.to_owned(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext::default()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            left: Mutex::new(Left::default()),
        };
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "bg-2", "kind": "toolCall", "status": "inProgress",
                             "tool": "shell", "args": "{\"command\":\"cargo test\"}"}}),
        );
        shared.notified(
            "item/updated",
            &json!({"item": {"itemId": "bg-2", "kind": "toolCall", "status": "inProgress",
                             "background": true, "callId": "call_bg2",
                             "tool": "shell", "args": "{\"command\":\"cargo test\"}"}}),
        );
        // A non-terminal `item/started` for backgroundTerminalCompletion with
        // no terminalStatus yet must not consume the running call as passed.
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "btc-1", "kind": "backgroundTerminalCompletion",
                             "status": "inProgress",
                             "backgroundTerminalCompletion": {"toolCallId": "call_bg2"}}}),
        );
        assert!(
            agents::BackgroundEnds::take(&shared).is_empty(),
            "inProgress backgroundTerminalCompletion must not be recorded as a pass"
        );
        shared.notified(
            "item/completed",
            &json!({"item": {"itemId": "btc-1", "kind": "backgroundTerminalCompletion",
                             "status": "completed",
                             "backgroundTerminalCompletion": {"toolCallId": "call_bg2",
                                                              "terminalStatus": "failed",
                                                              "exitCode": 1,
                                                              "output": "test failed"}}}),
        );
        let ended = agents::BackgroundEnds::take(&shared);
        assert_eq!(ended.len(), 1);
        assert!(ended[0].is_error, "real failure must be preserved");
    }

    #[test]
    fn audit_watch_stops_promptly_when_muse_session_closes() {
        let host = host(playing(|_, send| {
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "bg-c", "kind": "toolCall", "status": "inProgress",
                                "tool": "shell", "args": "{\"command\":\"sleep 60\"}"}}),
            );
            notify(
                send,
                "item/updated",
                json!({"item": {"itemId": "bg-c", "kind": "toolCall", "status": "inProgress",
                                "background": true, "callId": "call_bgc",
                                "tool": "shell", "args": "{\"command\":\"sleep 60\"}"}}),
            );
            completed(send);
            let send_close = send.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(120));
                notify(&send_close, "session/closed", json!({}));
            });
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let bridge = Arc::new(agents::Bridge::new(vec![Arc::new(driver)]));
        bridge.set_background_wait(Duration::from_secs(10));
        let model = agents::test_support::model("m");
        let context = agents::test_support::coding(vec![agents::test_support::user("run")]);
        let options = agents::test_support::options("s-muse-close");
        let mut first = agents::test_support::Collected::default();
        assert_eq!(
            bridge.run(&model, &context, &options, &mut first),
            Ok(agents::Step::Tools)
        );
        bridge
            .made_call(&first.tools()[0].0, &options.cancellation)
            .expect("bg start");
        // Next run enters Bridge::watch; session/closed arrives ~120ms later.
        let started = std::time::Instant::now();
        let mut second = agents::test_support::Collected::default();
        let step = bridge.run(&model, &context, &options, &mut second);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "Bridge::watch hung for {elapsed:?} after Muse closed the session"
        );
        // The command it left running is accounted for first, then the
        // failure is reported.
        assert_eq!(step, Ok(agents::Step::Tools));
        let (left, _) = &second.tools()[0];
        let _ = bridge.made_call(left, &options.cancellation);
        let mut third = agents::test_support::Collected::default();
        let step = bridge.run(&model, &context, &options, &mut third);
        assert!(
            step.is_err(),
            "closing the session during background wait must fail promptly, got {step:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn mid_turn_auto_compaction_refreshes_occupancy_and_ignores_turn_cumulative_usage() {
        let host = host(playing(|_, send| {
            // Step 1: large pre-compaction completion (with much larger cumulative total).
            notify(
                send,
                "session/tokenUsage",
                json!({
                    "turnId": "turn-1",
                    "modelId": "muse-ember-1.1",
                    "promptTokens": 150_000,
                    "totalTokens": 155_000,
                    "usage": {"inputTokens": 150_000, "outputTokens": 5_000, "cachedTokens": 90_000, "reasoningTokens": 1_000},
                    "cumulative": {"promptTokens": 860_000, "outputTokens": 40_000, "totalTokens": 900_000, "cachedTokens": 500_000, "reasoningTokens": 5_000, "completions": 10},
                }),
            );
            notify(
                send,
                "session/contextUsage",
                json!({"usedTokens": 155_000, "windowTokens": 1_007_997, "pressure": "warning"}),
            );
            // Mid-turn automatic agent-side compaction.
            notify(
                send,
                "item/started",
                json!({"item": {"itemId": "c-auto", "kind": "compaction", "status": "inProgress", "trigger": "auto"}}),
            );
            notify(
                send,
                "item/completed",
                json!({"item": {
                    "itemId": "c-auto", "kind": "compaction", "status": "completed",
                    "trigger": "auto", "outcome": "compacted",
                    "tokensBefore": 161_000, "tokensAfter": 31_000,
                }}),
            );
            notify(
                send,
                "session/contextUsage",
                json!({"usedTokens": 29_500, "windowTokens": 1_007_997, "pressure": "normal"}),
            );
            // Step 2: post-compaction model completion.
            notify(
                send,
                "session/tokenUsage",
                json!({
                    "turnId": "turn-1",
                    "modelId": "muse-ember-1.1",
                    "promptTokens": 31_000,
                    "totalTokens": 32_400,
                    "usage": {"inputTokens": 31_000, "outputTokens": 1_400, "cachedTokens": 20_000, "reasoningTokens": 400},
                    "cumulative": {"promptTokens": 891_000, "outputTokens": 41_400, "totalTokens": 932_400, "cachedTokens": 520_000, "reasoningTokens": 5_400, "completions": 11},
                }),
            );
            notify(
                send,
                "session/contextUsage",
                json!({"usedTokens": 32_400, "windowTokens": 1_007_997, "pressure": "normal"}),
            );
            // Turn ends with turn-cumulative aggregate usage (348,215 total across all calls).
            notify(
                send,
                "turn/completed",
                json!({
                    "turnId": "turn-1",
                    "terminal": "completed",
                    "usage": {"inputTokens": 340_000, "outputTokens": 8_215, "cachedTokens": 200_000, "reasoningTokens": 1_400},
                }),
            );
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let live = session.live_context().expect("live context");
        let events = collect(&session.send("keep going", "").expect("turn").events);

        assert!(
            events.contains(&Event::Notice(
                "Muse Code automatically compacted its context (161,000 → 31,000 tokens)."
                    .to_owned()
            )),
            "expected distinct automatic compaction notice with token delta, got {events:?}"
        );
        assert_eq!(
            live.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(32_400),
                window: Some(1_007_997),
            }
        );
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("expected Finished event, got {events:?}");
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        assert_eq!(finish.usage.input, 31_000);
        assert_eq!(finish.usage.output, 1_400);
        assert_eq!(finish.usage.total_tokens, 32_400);
        assert_eq!(finish.usage.cache_read, 20_000);
        assert_eq!(finish.usage.reasoning, Some(400));
    }

    #[test]
    fn compaction_ordering_variants_and_post_turn_context_usage_refresh() {
        let shared = Shared {
            session: "sess-ord".to_owned(),
            requested_key: crate::agents::DEFAULT_MODEL.to_owned(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext::default()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            left: Mutex::new(Left::default()),
        };

        // Ordering A: `session/contextUsage` arrives BEFORE `item/completed` (while compaction is in progress).
        shared.notified(
            "session/contextUsage",
            &json!({"usedTokens": 161_000, "windowTokens": 1_007_997, "pressure": "warning"}),
        );
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "c1", "kind": "compaction", "status": "inProgress", "trigger": "auto"}}),
        );
        shared.notified(
            "session/contextUsage",
            &json!({"usedTokens": 28_500, "windowTokens": 1_007_997, "pressure": "normal"}),
        );
        shared.notified(
            "item/completed",
            &json!({"item": {"itemId": "c1", "kind": "compaction", "status": "completed",
                             "trigger": "auto", "outcome": "compacted", "tokensBefore": 161_000, "tokensAfter": 31_000}}),
        );
        assert_eq!(
            shared.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(28_500),
                window: Some(1_007_997),
            },
            "authoritative post-compaction session/contextUsage must not be overwritten by tokensAfter"
        );

        // Ordering B: `item/completed` arrives WITHOUT `tokensAfter` and WITHOUT `session/contextUsage` yet.
        let (tx, rx) = mpsc::channel();
        *lock(&shared.fold) = Fold {
            events: Some(tx),
            turn: "t2".to_owned(),
            ..Fold::default()
        };
        shared.notified(
            "session/contextUsage",
            &json!({"usedTokens": 180_000, "windowTokens": 1_007_997, "pressure": "warning"}),
        );
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "c2", "kind": "compaction", "status": "inProgress", "trigger": "auto"}}),
        );
        shared.notified(
            "item/completed",
            &json!({"item": {"itemId": "c2", "kind": "compaction", "status": "completed",
                             "trigger": "auto", "outcome": "compacted"}}),
        );
        assert_eq!(
            shared.context(),
            ContextUsage {
                occupancy: ContextOccupancy::UnknownAfterCompaction,
                window: Some(1_007_997),
            },
            "stale pre-compaction occupancy must be cleared when neither tokensAfter nor post-compaction contextUsage arrived"
        );
        // Turn completes with stale cumulative usage; must not leak 348,215 into Finish.usage.
        shared.notified(
            "turn/completed",
            &json!({"turnId": "t2", "terminal": "completed",
                    "usage": {"inputTokens": 340_000, "outputTokens": 8_215, "cachedTokens": 0, "reasoningTokens": 0}}),
        );
        let events = rx.try_iter().collect::<Vec<_>>();
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("expected Finished, got {events:?}");
        };
        assert_eq!(finish.usage, llm::Usage::default());

        // Post-turn `session/contextUsage` arrives between turns (fold.events is now None):
        // LiveContext immediately reflects the refreshed occupancy.
        shared.notified(
            "session/contextUsage",
            &json!({"usedTokens": 27_000, "windowTokens": 1_007_997, "pressure": "normal"}),
        );
        assert_eq!(
            shared.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(27_000),
                window: Some(1_007_997),
            }
        );

        // Ordering C: failed or cancelled automatic compaction must not clobber occupancy.
        let (tx, rx) = mpsc::channel();
        *lock(&shared.fold) = Fold {
            events: Some(tx),
            turn: "t3".to_owned(),
            ..Fold::default()
        };
        shared.notified(
            "item/started",
            &json!({"item": {"itemId": "c3", "kind": "compaction", "status": "inProgress", "trigger": "auto"}}),
        );
        shared.notified(
            "item/completed",
            &json!({"item": {"itemId": "c3", "kind": "compaction", "status": "failed",
                             "trigger": "auto", "outcome": "failed", "reason": "summarizer_failed"}}),
        );
        assert_eq!(
            shared.context().occupancy,
            ContextOccupancy::Measured(27_000),
            "failed compaction must leave current occupancy intact"
        );
        let notices = rx.try_iter().collect::<Vec<_>>();
        assert!(
            notices.contains(&Event::Notice(
                "Muse Code's automatic compaction failed (summarizer_failed).".to_owned()
            )),
            "{notices:?}"
        );
    }

    #[test]
    fn goshcoder_compact_distinguishes_origin_refreshes_occupancy_and_handles_noop_ack() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_cb = Arc::clone(&count);
        let host = host(Arc::new(move |frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1"}}}),
                    );
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    notify(
                        send,
                        "session/contextUsage",
                        json!({"usedTokens": 161_000, "windowTokens": 1_007_997, "pressure": "warning"}),
                    );
                    completed(send);
                }
                Some("session/compact") => {
                    let call = count_cb.fetch_add(1, Ordering::AcqRel);
                    if call == 0 {
                        send(json!({
                            "id": frame["id"],
                            "result": {"commandId": frame["params"]["commandId"], "status": "accepted"},
                        }));
                        notify(
                            send,
                            "item/started",
                            json!({"item": {"itemId": "cm1", "kind": "compaction", "status": "inProgress", "trigger": "manual"}}),
                        );
                        notify(
                            send,
                            "item/completed",
                            json!({"item": {
                                "itemId": "cm1", "kind": "compaction", "status": "completed",
                                "trigger": "manual", "outcome": "compacted",
                                "tokensBefore": 161_000, "tokensAfter": 31_000,
                            }}),
                        );
                        let send_later = send.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(40));
                            notify(
                                &send_later,
                                "session/contextUsage",
                                json!({"usedTokens": 29_200, "windowTokens": 1_007_997, "pressure": "normal"}),
                            );
                        });
                    } else {
                        // MSP SS3.7: noop returns directly on the ack with NO compaction item.
                        send(json!({
                            "id": frame["id"],
                            "result": {
                                "commandId": frame["params"]["commandId"],
                                "status": "noop",
                                "reason": "no_compactable_history",
                            },
                        }));
                    }
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let live = session.live_context().expect("live context");
        collect(&session.send("work", "").expect("turn").events);
        assert_eq!(
            live.context().occupancy,
            ContextOccupancy::Measured(161_000)
        );

        // 1. Accepted /compact refreshes occupancy immediately and emits distinct GoshCoder notice.
        let running = session.compact("").expect("compact").expect("supported");
        let events = collect(&running.events);
        assert!(
            events.contains(&Event::Notice(
                "Muse Code compacted its context at GoshCoder's request (161,000 → 31,000 tokens)."
                    .to_owned()
            )),
            "{events:?}"
        );
        assert!(
            matches!(
                live.context().occupancy,
                ContextOccupancy::Measured(31_000 | 29_200)
            ),
            "occupancy must be refreshed before compact returns: {:?}",
            live.context()
        );
        // Post-compact `session/contextUsage` arriving between turns refines to 29,200.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while live.context().occupancy != ContextOccupancy::Measured(29_200)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(live.context().occupancy, ContextOccupancy::Measured(29_200));

        // 2. Direct `status: "noop"` ack settles immediately without hanging and preserves occupancy.
        let running = session
            .compact("")
            .expect("noop compact")
            .expect("supported");
        let events = collect(&running.events);
        assert!(
            events.contains(&Event::Notice(
                "Muse Code had nothing to compact at GoshCoder's request (no_compactable_history)."
                    .to_owned()
            )),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished(Finish {
                outcome: Outcome::Completed,
                ..
            }))
        ));
        assert_eq!(live.context().occupancy, ContextOccupancy::Measured(29_200));
    }

    #[test]
    fn model_list_context_limit_is_fallback_overridden_by_context_usage_and_cleared_on_model_change()
     {
        let host = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("model/list") => send(json!({
                    "id": frame["id"],
                    "result": {"models": [
                        {"modelId": "muse-ember-1.1", "displayLabel": "Muse Ember 1.1", "isDefault": true, "contextLimit": 1_048_576},
                        {"modelId": "muse-mini", "displayLabel": "Muse Mini", "isDefault": false, "contextLimit": 200_000},
                        {"modelId": "muse-unbounded", "displayLabel": "Muse Unbounded", "isDefault": false, "contextLimit": null},
                    ]},
                })),
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1", "modelId": "muse-ember-1.1"}}}),
                    );
                }
                Some("turn/start") => {
                    let input = frame["params"]["input"][0]["text"].as_str().unwrap_or("");
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    if input == "live-window" {
                        notify(
                            send,
                            "session/contextUsage",
                            json!({"usedTokens": 40_000, "windowTokens": 1_007_997, "pressure": "normal"}),
                        );
                    } else if input == "switch-mini" {
                        notify(
                            send,
                            "session/modelChanged",
                            json!({"modelId": "muse-mini", "providerId": "meta", "source": "user"}),
                        );
                    } else if input == "switch-unbounded" {
                        notify(
                            send,
                            "session/modelChanged",
                            json!({"modelId": "muse-unbounded", "providerId": "meta", "source": "user"}),
                        );
                        notify(
                            send,
                            "session/contextUsage",
                            json!({"usedTokens": 0, "pressure": "normal"}),
                        );
                    }
                    completed(send);
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        // Populate host.model_limits via `model/list`.
        assert_eq!(driver.models().expect("models").len(), 3);

        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let live = session.live_context().expect("live context");
        // Before any `session/contextUsage`, Rank-2 fallback comes from `model/list`.
        assert_eq!(
            live.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Unreported,
                window: Some(1_048_576),
            }
        );

        // Live `session/contextUsage.windowTokens` (1,007,997) overrides catalog `1,048,576`.
        collect(&session.send("live-window", "").expect("turn").events);
        assert_eq!(
            live.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(40_000),
                window: Some(1_007_997),
            }
        );

        // `session/modelChanged` clears stale live window and adopts new model's fallback.
        collect(&session.send("switch-mini", "").expect("turn").events);
        assert_eq!(live.context().window, Some(200_000));

        // Switching to a model with `contextLimit: null` + explicit `usedTokens: 0` with no windowTokens.
        collect(&session.send("switch-unbounded", "").expect("turn").events);
        assert_eq!(
            live.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(0),
                window: None,
            }
        );
    }

    #[test]
    fn resume_hydrates_context_usage_via_view_page_respecting_compaction_boundary() {
        let host = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/resume") => {
                    let id = frame["params"]["sessionId"].as_str().unwrap_or("sess-r");
                    send(json!({
                        "id": frame["id"],
                        "result": {"session": {"sessionId": id, "modelId": "muse-ember-1.1"}},
                    }));
                }
                Some("view/page") => {
                    let id = frame["params"]["sessionId"].as_str().unwrap_or("");
                    let events = if id == "sess-compacted-no-after" {
                        json!([
                            {"method": "session/contextUsage", "params": {"usedTokens": 161_000, "windowTokens": 1_007_997, "pressure": "warning"}},
                            {"method": "item/completed", "params": {"item": {"itemId": "c1", "kind": "compaction", "status": "completed", "outcome": "compacted", "trigger": "auto"}}},
                        ])
                    } else {
                        json!([
                            {"method": "session/contextUsage", "params": {"usedTokens": 161_000, "windowTokens": 1_007_997, "pressure": "warning"}},
                            {"method": "item/completed", "params": {"item": {"itemId": "c2", "kind": "compaction", "status": "completed", "outcome": "compacted", "trigger": "manual", "tokensAfter": 31_000}}},
                        ])
                    };
                    send(
                        json!({"id": frame["id"], "result": {"events": events, "nextCursor": null}}),
                    );
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));

        // Case A: compaction boundary with no tokensAfter -> UnknownAfterCompaction (never 161,000!), keeps effective window.
        let session_a = driver
            .open(&Spec {
                resume: Some("sess-compacted-no-after".to_owned()),
                ..spec(Role::Coding)
            })
            .expect("resume a");
        let live_a = session_a.live_context().expect("live a");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while live_a.context().occupancy == ContextOccupancy::Unreported
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            live_a.context(),
            ContextUsage {
                occupancy: ContextOccupancy::UnknownAfterCompaction,
                window: Some(1_007_997),
            }
        );

        // Case B: compaction boundary with tokensAfter -> Measured(31_000) + effective window.
        let session_b = driver
            .open(&Spec {
                resume: Some("sess-compacted-after".to_owned()),
                ..spec(Role::Coding)
            })
            .expect("resume b");
        let live_b = session_b.live_context().expect("live b");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while live_b.context().occupancy == ContextOccupancy::Unreported
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            live_b.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(31_000),
                window: Some(1_007_997),
            }
        );

        // Case C: live notification beats slower hydration and must not be overwritten.
        let shared = Shared {
            session: "sess-race".to_owned(),
            requested_key: crate::agents::DEFAULT_MODEL.to_owned(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(MuseContext::default()),
            model_limits: Arc::new(ModelLimits::default()),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(MuseRuntimeIdentity::default())),
            left: Mutex::new(Left::default()),
        };
        shared.notified(
            "session/contextUsage",
            &json!({"usedTokens": 45_000, "windowTokens": 1_007_997, "pressure": "normal"}),
        );
        shared.hydrate_from_page(&[json!({
            "method": "session/contextUsage",
            "params": {"usedTokens": 12_000, "windowTokens": 200_000, "pressure": "normal"},
        })]);
        assert_eq!(
            shared.context(),
            ContextUsage {
                occupancy: ContextOccupancy::Measured(45_000),
                window: Some(1_007_997),
            }
        );
    }

    #[test]
    fn bridge_context_usage_updates_mid_turn_without_blocking_isolates_consult_and_refreshes_on_compact()
     {
        let release_turn = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release_cb = Arc::clone(&release_turn);
        let session_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter_cb = Arc::clone(&session_counter);
        let host = host(Arc::new(move |frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") => {
                    let n = counter_cb.fetch_add(1, Ordering::AcqRel);
                    let id = if n == 0 { "coding-1" } else { "consult-1" };
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": id, "modelId": "muse-ember-1.1"}}}),
                    );
                }
                Some("turn/start") => {
                    let session_id = frame["params"]["sessionId"].as_str().unwrap_or("");
                    let turn_id = format!("t-{session_id}");
                    send(json!({"id": frame["id"], "result": {"turnId": turn_id}}));
                    if session_id == "consult-1" {
                        // Advisor consultation with completely different usage/window.
                        send(json!({
                            "jsonrpc": "2.0",
                            "method": "session/contextUsage",
                            "params": {"sessionId": "consult-1", "usedTokens": 5_000, "windowTokens": 128_000, "pressure": "normal"},
                        }));
                        send(json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {"sessionId": "consult-1", "turnId": turn_id, "terminal": "completed"},
                        }));
                        return;
                    }
                    // Coding session: open a slow tool call so Bridge::run holds lock(&live),
                    // emit pre-compaction contextUsage, then mid-turn auto-compaction, then wait for release.
                    let send_bg = send.clone();
                    let release_bg = Arc::clone(&release_cb);
                    thread::spawn(move || {
                        let emit = |method: &str, mut params: Value| {
                            params["sessionId"] = json!("coding-1");
                            send_bg(json!({"jsonrpc": "2.0", "method": method, "params": params}));
                        };
                        emit(
                            "session/contextUsage",
                            json!({"usedTokens": 150_000, "windowTokens": 1_007_997, "pressure": "warning"}),
                        );
                        emit(
                            "item/started",
                            json!({"item": {"itemId": "tool-1", "kind": "toolCall", "status": "inProgress",
                                            "tool": "shell", "args": "{\"command\":\"cargo test\"}"}}),
                        );
                        // Wait until the test observes 150,000 mid-turn, then auto-compact mid-turn.
                        let (lock_flag, cv) = &*release_bg;
                        let mut stage = lock_flag.lock().unwrap();
                        while !*stage {
                            stage = cv.wait(stage).unwrap();
                        }
                        emit(
                            "item/started",
                            json!({"item": {"itemId": "c-mid", "kind": "compaction", "status": "inProgress", "trigger": "auto"}}),
                        );
                        emit(
                            "item/completed",
                            json!({"item": {"itemId": "c-mid", "kind": "compaction", "status": "completed",
                                            "trigger": "auto", "outcome": "compacted",
                                            "tokensBefore": 150_000, "tokensAfter": 29_000}}),
                        );
                        emit(
                            "session/contextUsage",
                            json!({"usedTokens": 29_000, "windowTokens": 1_007_997, "pressure": "normal"}),
                        );
                        emit(
                            "item/completed",
                            json!({"item": {"itemId": "tool-1", "kind": "toolCall", "status": "completed",
                                            "tool": "shell", "args": "{\"command\":\"cargo test\"}", "visibleOutput": "ok"}}),
                        );
                        emit(
                            "turn/completed",
                            json!({"turnId": "t-coding-1", "terminal": "completed",
                                   "usage": {"inputTokens": 340_000, "outputTokens": 8_215, "cachedTokens": 0, "reasoningTokens": 0}}),
                        );
                    });
                }
                Some("session/compact") => {
                    let session_id = frame["params"]["sessionId"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    send(
                        json!({"id": frame["id"], "result": {"commandId": frame["params"]["commandId"], "status": "accepted"}}),
                    );
                    send(json!({
                        "jsonrpc": "2.0", "method": "item/started",
                        "params": {"sessionId": session_id, "item": {"itemId": "cm", "kind": "compaction", "status": "inProgress", "trigger": "manual"}},
                    }));
                    send(json!({
                        "jsonrpc": "2.0", "method": "item/completed",
                        "params": {"sessionId": session_id, "item": {"itemId": "cm", "kind": "compaction", "status": "completed",
                                                                     "trigger": "manual", "outcome": "compacted",
                                                                     "tokensBefore": 29_000, "tokensAfter": 14_500}},
                    }));
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let bridge = Arc::new(agents::Bridge::new(vec![Arc::new(driver)]));
        let mut model = agents::test_support::model("muse-ember-1.1");
        model.provider = PROVIDER_ID.to_owned();
        let context = agents::test_support::coding(vec![agents::test_support::user("run suite")]);
        let options = agents::test_support::options("sess-bridge-ctx");

        // Run first step of coding turn in a thread; while Bridge::run is active,
        // `bridge.context_usage` must observe 150,000 / 1,007,997 without blocking.
        let b_run = Arc::clone(&bridge);
        let m_run = model.clone();
        let c_run = context.clone();
        let o_run = options.clone();
        let worker = thread::spawn(move || {
            let mut sink = agents::test_support::Collected::default();
            let step = b_run.run(&m_run, &c_run, &o_run, &mut sink);
            (step, sink)
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_mid_turn = None;
        while std::time::Instant::now() < deadline {
            let u = bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx");
            if u == Some(ContextUsage {
                occupancy: ContextOccupancy::Measured(150_000),
                window: Some(1_007_997),
            }) {
                saw_mid_turn = u;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_mid_turn.is_some(),
            "expected non-blocking mid-turn occupancy 150,000 / 1,007,997"
        );

        // Release mid-turn auto-compaction and tool completion.
        {
            let (lock_flag, cv) = &*release_turn;
            *lock_flag.lock().unwrap() = true;
            cv.notify_all();
        }
        let (step, sink) = worker.join().expect("worker joined");
        assert_eq!(step, Ok(agents::Step::Tools));
        bridge
            .made_call(&sink.tools()[0].0, &options.cancellation)
            .expect("tool result");
        let mut second = agents::test_support::Collected::default();
        assert_eq!(
            bridge.run(&model, &context, &options, &mut second),
            Ok(agents::Step::Done)
        );
        // Occupancy refreshed immediately to 29,000 (not 150,000 and not 348,215!).
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx"),
            Some(ContextUsage {
                occupancy: ContextOccupancy::Measured(29_000),
                window: Some(1_007_997),
            })
        );
        // Wrong model id does not receive this session's context usage.
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "other-model", "sess-bridge-ctx"),
            None
        );

        // Role::Consult on the SAME session_id must NOT overwrite coding session context.
        let consult_ctx = llm::Context {
            system_prompt: "review".to_owned(),
            messages: vec![agents::test_support::user("check")],
            tools: Vec::new(),
        };
        let mut consult_sink = agents::test_support::Collected::default();
        assert_eq!(
            bridge.run(&model, &consult_ctx, &options, &mut consult_sink),
            Ok(agents::Step::Done)
        );
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx"),
            Some(ContextUsage {
                occupancy: ContextOccupancy::Measured(29_000),
                window: Some(1_007_997),
            }),
            "consultation must never overwrite coding session context usage"
        );

        // GoshCoder-initiated /compact refreshes occupancy immediately and states origin.
        let told = bridge
            .compact(PROVIDER_ID, "sess-bridge-ctx", "", &|| false)
            .expect("compact");
        assert!(
            told.contains("at GoshCoder's request") && told.contains("29,000 → 14,500 tokens"),
            "{told}"
        );
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx"),
            Some(ContextUsage {
                occupancy: ContextOccupancy::Measured(14_500),
                window: Some(1_007_997),
            })
        );

        // Resting idle preserves the last known snapshot until resumed; close_all clears it.
        assert!(bridge.rest_idle(Duration::ZERO) >= 1);
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx"),
            Some(ContextUsage {
                occupancy: ContextOccupancy::Measured(14_500),
                window: Some(1_007_997),
            })
        );
        bridge.close_all();
        assert_eq!(
            bridge.context_usage(PROVIDER_ID, "muse-ember-1.1", "sess-bridge-ctx"),
            None
        );
    }

    #[test]
    fn muse_reports_multi_window_allowance_and_distinct_session_tokens() {
        let now_ms = agents::now_epoch_ms();
        let reset_window = now_ms + 3 * 3_600 * 1_000;
        let reset_weekly = now_ms + 4 * 86_400 * 1_000;
        let fake = host(Arc::new(move |frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("usage/read") => send(json!({
                    "id": frame["id"],
                    "result": {
                        "tier": "pro",
                        "window": {"usedPercent": 38.0, "resetsAtMs": reset_window},
                        "weekly": {"usedPercent": 15.0, "resetsAtMs": reset_weekly}
                    }
                })),
                Some("session/start") => send(json!({
                    "id": frame["id"],
                    "result": {"session": {"sessionId": "muse-allow-1", "modelId": "muse-ember-1.1"}}
                })),
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "t1"}}));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/contextUsage",
                        "params": {"sessionId": "muse-allow-1", "usedTokens": 348_215, "windowTokens": 1_048_576, "pressure": "normal"}
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/tokenUsage",
                        "params": {
                            "sessionId": "muse-allow-1",
                            "cumulative": {"inputTokens": 1_200_000, "outputTokens": 400_000, "reasoningTokens": 200_000, "totalTokens": 1_800_000}
                        }
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "usage/changed",
                        "params": {
                            "tier": "pro",
                            "window": {"usedPercent": 42.0, "resetsAtMs": reset_window},
                            "weekly": {"usedPercent": 18.0, "resetsAtMs": reset_weekly}
                        }
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {"sessionId": "muse-allow-1", "turnId": "t1", "status": "completed"}
                    }));
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&fake.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("open");
        let events = collect(&session.send("check", "").expect("turn").events);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::SessionTokens(t) if t.effective_total() == 1_800_000)),
            "expected cumulative SessionTokens event: {events:?}"
        );
        let snap = driver.allowance().expect("allowance snapshot");
        assert_eq!(snap.kind, agents::AllowanceKind::Reported);
        assert_eq!(snap.plan_label.as_deref(), Some("pro"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].label, "window");
        assert_eq!(snap.windows[0].remaining_percent, Some(58.0));
        assert_eq!(snap.windows[1].label, "weekly");
        assert_eq!(snap.windows[1].remaining_percent, Some(82.0));

        // Cancelled refresh returns None immediately.
        let cancel = crate::agent::CancellationToken::default();
        cancel.cancel();
        assert!(driver.refresh_allowance(&cancel).is_none());

        // Clear allowance on auth switch.
        driver.clear_allowance();
        assert!(driver.allowance().is_none());
    }

    #[test]
    fn muse_read_only_resume_fallback_enforces_deny_unmatched() {
        let saw_deny_unmatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cb = Arc::clone(&saw_deny_unmatched);
        let fake = host(Arc::new(move |frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/resume") => {
                    let profile = frame["params"]["permissionProfile"].as_str().unwrap_or("");
                    if profile == ":read-only" {
                        send(json!({
                            "id": frame["id"],
                            "error": {"code": -32602, "message": "unknown permissionProfile"}
                        }));
                    } else {
                        send(json!({
                            "id": frame["id"],
                            "result": {"session": {"sessionId": "s-ro", "modelId": "muse-ember-1.1"}}
                        }));
                    }
                }
                Some("session/setApprovalMode") => {
                    if frame["params"]["mode"] == "denyUnmatched" {
                        saw_cb.store(true, Ordering::Release);
                    }
                    send(json!({"id": frame["id"], "result": {}}));
                }
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&fake.launcher));
        let mut s = spec(Role::Consult);
        s.resume = Some("s-ro".to_owned());
        let session = driver.open(&s).expect("resumed read-only session");
        assert!(
            saw_deny_unmatched.load(Ordering::Acquire),
            "read-only resume fallback must enforce session/setApprovalMode(denyUnmatched)"
        );
        assert!(session.holds_to_reading());
    }

    #[test]
    fn muse_stale_initial_usage_read_does_not_clobber_newer_push_or_clear() {
        use std::sync::mpsc;

        // 1. A delayed startup `usage/read` response must not overwrite a newer
        //    `usage/changed` push notification that arrived first.
        {
            let now_ms = agents::now_epoch_ms();
            let reset_window = now_ms + 3 * 3_600 * 1_000;
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = host(Arc::new(move |frame, send| {
                match frame.get("method").and_then(Value::as_str) {
                    Some("usage/read") => {
                        let id = frame["id"].clone();
                        let send = Arc::clone(send);
                        let seen = read_seen_tx.clone();
                        let rx = Arc::clone(&release_rx);
                        thread::spawn(move || {
                            let _ = seen.send(());
                            let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                            send(json!({
                                "id": id,
                                "result": {
                                    "tier": "pro",
                                    "window": {"usedPercent": 38.0, "resetsAtMs": reset_window}
                                }
                            }));
                        });
                    }
                    Some("session/start") => send(json!({
                        "id": frame["id"],
                        "result": {"session": {"sessionId": "muse-race-1", "modelId": "muse-ember-1.1"}}
                    })),
                    Some("turn/start") => {
                        send(json!({"id": frame["id"], "result": {"turnId": "t1"}}));
                        send(json!({
                            "jsonrpc": "2.0",
                            "method": "usage/changed",
                            "params": {
                                "tier": "pro",
                                "window": {"usedPercent": 42.0, "resetsAtMs": reset_window}
                            }
                        }));
                        send(json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {"sessionId": "muse-race-1", "turnId": "t1", "status": "completed"}
                        }));
                    }
                    _ => {}
                }
            }));
            let driver = MuseDriver::with_launcher(Arc::clone(&fake.launcher));
            let mut session = driver.open(&spec(Role::Coding)).expect("open");
            // Wait until the startup `usage/read` request is definitely in flight.
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup usage/read arrived");
            // Complete a turn that delivers a newer `usage/changed` (42% used => 58% remaining).
            let _ = collect(&session.send("check", "").expect("turn").events);
            assert_eq!(
                driver.allowance().expect("push snapshot").windows[0].remaining_percent,
                Some(58.0)
            );
            // Release the delayed initial `usage/read` (38% used => 62% remaining).
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert_eq!(
                driver.allowance().expect("allowance snapshot").windows[0].remaining_percent,
                Some(58.0),
                "stale startup usage/read must never overwrite a newer usage/changed snapshot"
            );
        }

        // 2. A delayed startup `usage/read` response must not resurrect an
        //    allowance snapshot after `clear_allowance()` (e.g. auth switch).
        {
            let now_ms = agents::now_epoch_ms();
            let reset_window = now_ms + 3 * 3_600 * 1_000;
            let (read_seen_tx, read_seen_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let fake = host(Arc::new(move |frame, send| {
                match frame.get("method").and_then(Value::as_str) {
                    Some("usage/read") => {
                        let id = frame["id"].clone();
                        let send = Arc::clone(send);
                        let seen = read_seen_tx.clone();
                        let rx = Arc::clone(&release_rx);
                        thread::spawn(move || {
                            let _ = seen.send(());
                            let _ = lock(&rx).recv_timeout(Duration::from_secs(5));
                            send(json!({
                                "id": id,
                                "result": {
                                    "tier": "pro",
                                    "window": {"usedPercent": 38.0, "resetsAtMs": reset_window}
                                }
                            }));
                        });
                    }
                    Some("session/start") => send(json!({
                        "id": frame["id"],
                        "result": {"session": {"sessionId": "muse-race-2", "modelId": "muse-ember-1.1"}}
                    })),
                    _ => {}
                }
            }));
            let driver = MuseDriver::with_launcher(Arc::clone(&fake.launcher));
            let _session = driver.open(&spec(Role::Coding)).expect("open");
            read_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("startup usage/read arrived");
            driver.clear_allowance();
            let _ = release_tx.send(());
            thread::sleep(Duration::from_millis(50));
            assert!(
                driver.allowance().is_none(),
                "stale startup usage/read must never resurrect a cleared allowance snapshot"
            );
        }
    }

    #[test]
    fn muse_usage_preserves_live_resets_at_ms_account_scope_and_model_pools() {
        let now = agents::now_epoch_ms();
        let weekly_reset = now + (4 * 86_400 + 12 * 3_600) * 1_000;
        let payload = json!({
            "tier": "pro",
            "accountId": "acct-muse-primary",
            "weekly": { "usedPercent": 22.0, "resetsAtMs": weekly_reset },
            "modelQuotas": [
                { "model": "Wonder Full", "label": "weekly", "remainingPercent": 61.0, "resetsAtMs": weekly_reset }
            ]
        });
        let snap = parse_muse_usage(&payload, now).expect("parse muse usage");
        assert_eq!(snap.auth_scope, "agent-signin:acct-muse-primary");
        assert_eq!(snap.plan_label.as_deref(), Some("pro"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].resets_at_ms, Some(weekly_reset));
        assert_eq!(snap.windows[0].pool, None);
        assert!((snap.windows[0].remaining_percent.unwrap() - 78.0).abs() < 0.01);
        // Live countdown ticks down without re-fetching when evaluated 2 days later.
        let later = snap.windows[0].resets_display(now + 2 * 86_400 * 1_000);
        assert_eq!(later.as_deref(), Some("in 2d 12h"));
        assert_eq!(snap.windows[1].pool.as_deref(), Some("Wonder Full"));
        assert!((snap.windows[1].remaining_percent.unwrap() - 61.0).abs() < 0.01);
    }

    #[test]
    fn muse_driver_verifies_session_start_and_mid_session_model_changes() {
        let rev_before = agents::model_identity_revision();
        let fake = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("model/list") => send(json!({
                    "id": frame["id"],
                    "result": {
                        "models": [
                            {"modelId": "muse-wonder-full-1.0", "label": "Wonder Full 1.0", "isDefault": true},
                            {"modelId": "muse-ember-1.1", "label": "Ember 1.1", "isDefault": false}
                        ]
                    }
                })),
                Some("session/start") => send(json!({
                    "id": frame["id"],
                    "result": {"session": {"sessionId": "muse-ident-1", "modelId": "muse-wonder-full-1.0"}}
                })),
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "t1"}}));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/modelChanged",
                        "params": {"sessionId": "muse-ident-1", "modelId": "muse-ember-1.1"}
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {"sessionId": "muse-ident-1", "turnId": "t1", "status": "completed"}
                    }));
                }
                _ => {}
            }
        }));

        let driver = MuseDriver::with_launcher(Arc::clone(&fake.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("open muse");
        let after_start = driver.resolve_model_identity("default", None);
        assert_eq!(
            after_start.source,
            agents::ModelIdentitySource::VerifiedRuntime
        );
        assert_eq!(
            after_start.resolved_id.as_deref(),
            Some("muse-wonder-full-1.0")
        );
        assert_eq!(after_start.display_model_name(), "Wonder Full 1.0");
        assert!(agents::model_identity_revision() > rev_before);

        // Dynamic mid-session model switch updates verified runtime identity automatically.
        let _ = collect(&session.send("switch", "max").expect("turn").events);
        let after_switch = driver.resolve_model_identity("default", None);
        assert_eq!(after_switch.resolved_id.as_deref(), Some("muse-ember-1.1"));
        assert_eq!(after_switch.display_model_name(), "Ember 1.1");
    }

    #[test]
    fn r26_p1_13_host_replacement_and_writer_drop_run_outside_mutexes() {
        // Prove BOTH:
        // (1) Replacing a dead host in `MuseDriver::host()` executes `Host::drop()` -> `stop()`
        //     strictly OUTSIDE `self.host` mutex (so inspecting/locking `self.host` in the
        //     displaced writer's destructor succeeds without deadlock!).
        // (2) `Host::stop()` drops the previous writer strictly OUTSIDE `host.writer` mutex!
        let driver_slot: Arc<Mutex<Option<Arc<MuseDriver>>>> = Arc::new(Mutex::new(None));
        let host_slot: Arc<Mutex<Option<Arc<Host>>>> = Arc::new(Mutex::new(None));
        let saw_unlocked_drop = Arc::new(AtomicBool::new(false));
        let saw_unlocked_writer = Arc::new(AtomicBool::new(false));

        struct ProbeDropWriter {
            driver_slot: Arc<Mutex<Option<Arc<MuseDriver>>>>,
            host_slot: Arc<Mutex<Option<Arc<Host>>>>,
            saw_unlocked_drop: Arc<AtomicBool>,
            saw_unlocked_writer: Arc<AtomicBool>,
            inner: std::io::Sink,
        }
        impl std::io::Write for ProbeDropWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.inner.write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }
        impl Drop for ProbeDropWriter {
            fn drop(&mut self) {
                if let Some(drv) = lock(&self.driver_slot).as_ref()
                    && drv.host.try_lock().is_ok()
                {
                    self.saw_unlocked_drop.store(true, Ordering::SeqCst);
                }
                if let Some(h) = lock(&self.host_slot).as_ref()
                    && h.writer.try_lock().is_ok()
                {
                    self.saw_unlocked_writer.store(true, Ordering::SeqCst);
                }
            }
        }

        let fake = host(Arc::new(|_, _| {}));
        let driver = Arc::new(MuseDriver::with_launcher(Arc::clone(&fake.launcher)));
        *lock(&driver_slot) = Some(Arc::clone(&driver));

        // Install a dead host carrying our `ProbeDropWriter` into `driver.host`.
        let dead_host = Host::start(
            (fake.launcher)().expect("launch dead host"),
            Arc::clone(&driver.allowance),
            Arc::clone(&driver.runtime_identity),
        );
        dead_host.alive.store(false, Ordering::Release);
        *lock(&dead_host.writer) = Box::new(ProbeDropWriter {
            driver_slot: Arc::clone(&driver_slot),
            host_slot: Arc::clone(&host_slot),
            saw_unlocked_drop: Arc::clone(&saw_unlocked_drop),
            saw_unlocked_writer: Arc::clone(&saw_unlocked_writer),
            inner: std::io::sink(),
        });
        // First verify `Host::stop()` drops displaced writer outside `host.writer`:
        *lock(&host_slot) = Some(Arc::clone(&dead_host));
        dead_host.stop();
        assert!(
            saw_unlocked_writer.load(Ordering::SeqCst),
            "R26-P1-13: Host::stop() MUST drop displaced writer strictly OUTSIDE self.writer mutex!"
        );
        *lock(&host_slot) = None;

        // R30-P2-01: Deterministically join the dead host's background reader thread instead of
        // polling so `driver.host` unconditionally holds the sole strong reference regardless of
        // OS scheduling delays.
        dead_host.join_reader_for_test();
        assert_eq!(
            Arc::strong_count(&dead_host),
            1,
            "dead host background reader thread must exit before sole-reference replacement check"
        );

        // Reinstall a fresh `ProbeDropWriter` on the dead host and drop our local `Arc` so
        // `driver.host` holds the sole strong reference; then call `driver.host()` to replace it!
        saw_unlocked_drop.store(false, Ordering::SeqCst);
        *lock(&dead_host.writer) = Box::new(ProbeDropWriter {
            driver_slot: Arc::clone(&driver_slot),
            host_slot: Arc::clone(&host_slot),
            saw_unlocked_drop: Arc::clone(&saw_unlocked_drop),
            saw_unlocked_writer: Arc::clone(&saw_unlocked_writer),
            inner: std::io::sink(),
        });
        *lock(&driver.host) = Some(dead_host);

        let replacement = driver.host().expect("driver.host() must replace dead host");
        assert!(replacement.alive.load(Ordering::Acquire));
        assert!(
            saw_unlocked_drop.load(Ordering::SeqCst),
            "R26-P1-13: replacing a dead host in MuseDriver::host() MUST drop it strictly OUTSIDE self.host mutex!"
        );
        replacement.stop();
        *lock(&driver_slot) = None;
    }
}
