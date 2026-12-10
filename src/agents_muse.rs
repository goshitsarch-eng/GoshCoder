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
//! - `session/start` (and `session/resume`), `turn/start`, `turn/steer`,
//!   `turn/interrupt`;
//! - the `item/started`, `item/updated`, `item/delta` and `item/completed`
//!   notifications for what the agent says and does, and `turn/completed`;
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
        self, Answer, Ask, AskKind, Choice, Control, Driver, Event, Failure, FailureKind, Finish,
        Outcome, Permissions, Question, Reply, Role, Running, Session, Spec, ToolEnd, ToolStart,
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

/// One running `muse serve` and everything in flight on it.
struct Host {
    writer: Mutex<Box<dyn Write + Send>>,
    waiting: Mutex<BTreeMap<u64, Waiter>>,
    next_request: AtomicU64,
    sessions: Mutex<BTreeMap<String, Arc<Shared>>>,
    alive: AtomicBool,
    /// Whether the connection began with the capability to give a session
    /// MCP servers of its own.
    session_mcp: AtomicBool,
    child: Mutex<Option<Child>>,
    stderr: Mutex<VecDeque<String>>,
}

impl Host {
    fn start(wire: Wire) -> Arc<Self> {
        let host = Arc::new(Self {
            writer: Mutex::new(wire.input),
            waiting: Mutex::new(BTreeMap::new()),
            next_request: AtomicU64::new(1),
            sessions: Mutex::new(BTreeMap::new()),
            alive: AtomicBool::new(true),
            session_mcp: AtomicBool::new(false),
            child: Mutex::new(wire.child),
            stderr: Mutex::new(VecDeque::new()),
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
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    reader.receive(&message);
                }
            }
            reader.lost();
        });
        host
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
        *lock(&self.writer) = Box::new(std::io::sink());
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
}

struct Shared {
    session: String,
    fold: Mutex<Fold>,
    /// How many tokens the session's context holds, once Muse Code has
    /// said; zero until then.
    window: AtomicU64,
    /// What the session left running in the background. It outlives a
    /// turn: such a call usually ends after the turn that started it.
    left: Mutex<Left>,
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
}

impl agents::BackgroundEnds for Shared {
    fn take(&self) -> Vec<ToolEnd> {
        std::mem::take(&mut lock(&self.left).ended)
    }
}

impl Shared {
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
    /// or, with none open, kept for whoever asks
    /// ([`agents::BackgroundEnds`]).
    fn ended_in_background(&self, end: ToolEnd) {
        let open = lock(&self.fold).events.is_some();
        if open {
            self.emit(Event::BackgroundFinished(end));
        } else {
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
            "approval/request" | "approval/requested" => self.approval(params),
            "approval/resolved" => self.settled(&text(Some(params), "approvalId")),
            "userInput/request" | "userInput/requested" => self.question(params),
            "userInput/settled" => self.settled(&text(Some(params), "userInputId")),
            "turn/completed" => self.turn_completed(params),
            "session/closed" => {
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
            if let Some(left) = self.left_running(&text(facts, "toolCallId")) {
                let ended = text(facts, "terminalStatus");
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
        {
            let mut fold = lock(&self.fold);
            let spoke = fold.spoke;
            let asked_to_compact = fold.compacting;
            let mut spoke_now = false;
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
                    if terminal && !state.finished {
                        state.finished = true;
                        let outcome = text(Some(item), "outcome");
                        let reason = text(Some(item), "reason");
                        match outcome.as_str() {
                            "failed" | "cancelled" => {
                                events.push(Event::Notice(format!(
                                    "Muse Code did not compact its context{}.",
                                    if reason.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" ({reason})")
                                    }
                                )));
                            }
                            "noop" => {
                                if asked_to_compact {
                                    events.push(Event::Notice(
                                        "Muse Code had nothing to compact.".to_owned(),
                                    ));
                                }
                            }
                            _ => events
                                .push(Event::Notice("Muse Code compacted its context.".to_owned())),
                        }
                        if asked_to_compact {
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
        }
        if left_running {
            self.leave_running(item);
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
        {
            let fold = lock(&self.fold);
            let turn = text(Some(params), "turnId");
            if !fold.turn.is_empty() && !turn.is_empty() && fold.turn != turn {
                return;
            }
        }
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
        let usage = llm::Usage {
            input,
            output,
            cache_read: cached,
            reasoning: Some(count("reasoningTokens")).filter(|tokens| *tokens > 0),
            total_tokens: input + output,
            ..llm::Usage::default()
        };
        let outcome = match text(Some(params), "terminal").as_str() {
            "completed" => Outcome::Completed,
            "cancelled" => Outcome::Cancelled,
            _ => Outcome::Failed(turn_failure(params)),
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
        let mut slot = lock(&self.host);
        if let Some(host) = slot.as_ref()
            && host.alive.load(Ordering::Acquire)
        {
            return Ok(Arc::clone(host));
        }
        // A session is given MCP servers of its own only on a connection
        // that asked for the capability when it began. It is asked for
        // always; a host that will not begin with it is begun without.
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
        let mut host = Host::start((self.launcher)()?);
        let mut answer = greet(&host, true);
        if matches!(answer, Ok(Err(_))) {
            host.stop();
            host = Host::start((self.launcher)()?);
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
        *slot = Some(Arc::clone(&host));
        // What it offers is asked once, beside whatever was asked for.
        if let Some(notes) = self.notes.clone() {
            let listing = Arc::clone(&host);
            thread::spawn(move || {
                if let Ok(listed) = listing.request("model/list", json!({}), REQUEST_TIMEOUT) {
                    notes(PROVIDER_ID, &listed_models(&listed));
                }
            });
        }
        Ok(host)
    }

    /// The models Muse Code offers, as it lists them: `(id, label)`.
    pub fn models(&self) -> Result<Vec<(String, String)>, Failure> {
        let listed = self
            .host()?
            .request("model/list", json!({}), REQUEST_TIMEOUT)?;
        Ok(listed_models(&listed))
    }

    /// The plan's allowance as Muse Code last saw it, in words; `None` when
    /// it reports none (pay-as-you-go, or nothing observed yet).
    pub fn usage(&self) -> Option<String> {
        let read = self
            .host()
            .ok()?
            .request("usage/read", json!({}), REQUEST_TIMEOUT)
            .ok()?;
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

    fn rest(&self) {
        self.openings.unless_opening(|| {
            let mut slot = lock(&self.host);
            if let Some(host) = slot.as_ref()
                && lock(&host.sessions).is_empty()
            {
                host.stop();
                *slot = None;
            }
        });
    }

    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
        let _opening = self.openings.begin();
        let host = self.host()?;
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
                    if permissions == Permissions::Full {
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
        let shared = Arc::new(Shared {
            session: session.clone(),
            fold: Mutex::new(Fold::default()),
            window: AtomicU64::new(0),
            left: Mutex::new(Left::default()),
        });
        lock(&host.sessions).insert(session, Arc::clone(&shared));
        // A session resumed to run without asking, on a host that would
        // not give the profile, has its approvals switched off instead.
        if notice.is_some() && spec.resume.is_some() {
            host.request(
                "session/setApprovalMode",
                json!({"commandId": command_id(), "sessionId": shared.session, "mode": "allowAll"}),
                REQUEST_TIMEOUT,
            )?;
        }
        Ok(Box::new(MuseSession {
            host,
            shared,
            instructions: spec.instructions.clone(),
            read_only: spec.role == Role::Consult,
            notice,
            sized: false,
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
    /// Said at the start of the first turn, then dropped.
    notice: Option<String>,
    /// Whether the size of the session's context has been asked for.
    sized: bool,
    /// Which of the MCP servers it was opened with it was not given.
    left_out: Vec<String>,
}

impl Session for MuseSession {
    fn id(&self) -> String {
        self.shared.session.clone()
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
        if let Some(notice) = self.notice.take() {
            self.shared.emit(Event::Notice(notice));
        }
        // Said again with each turn: an answer that came after the turn it
        // was asked beside had ended was heard by nobody.
        let window = self.shared.window.load(Ordering::Relaxed);
        if window > 0 {
            self.shared.emit(Event::Window(window));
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
        if !effort.is_empty() {
            params["reasoningEffort"] = json!(effort);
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
        // How large the session's context is, asked once and beside the
        // turn, which does not wait for it. A host without the request
        // leaves the catalog's figure standing.
        if !std::mem::replace(&mut self.sized, true) {
            let host = Arc::clone(&self.host);
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || {
                if let Ok(Ok(usage)) = host.call(
                    "session/contextUsage",
                    json!({"sessionId": shared.session}),
                    Duration::from_secs(10),
                ) && let Some(window) = context_window(&usage)
                {
                    shared.window.store(window, Ordering::Relaxed);
                    shared.emit(Event::Window(window));
                }
            });
        }
        Ok(Running {
            events: receiver,
            control: Arc::new(MuseControl {
                host: Arc::clone(&self.host),
                shared: Arc::clone(&self.shared),
                turn,
            }),
        })
    }

    /// `session/compact`: it ends with a compaction item, not with a turn.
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
        if let Err(failure) = asked {
            lock(&self.shared.fold).events = None;
            return Err(failure);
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
            .request("turn/interrupt", params, REQUEST_TIMEOUT)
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

/// `model/list`'s answer as `(id, label)`.
/// `windowTokens` of a `session/contextUsage` answer, wherever in it the
/// counts are.
fn context_window(answer: &Value) -> Option<u64> {
    [
        Some(answer),
        answer.get("usage"),
        answer.get("contextUsage"),
    ]
    .into_iter()
    .flatten()
    .find_map(|counts| counts.get("windowTokens").and_then(Value::as_u64))
    .filter(|tokens| *tokens > 0)
}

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
            fold: Mutex::new(Fold::default()),
            window: AtomicU64::new(0),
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

    /// How large a session's context is, asked once beside its first turn,
    /// which does not wait for the answer, and said again with each turn
    /// after it.
    #[test]
    fn the_size_of_a_sessions_context_is_asked_once() {
        let host = host(Arc::new(|frame, send| {
            match frame.get("method").and_then(Value::as_str) {
                Some("session/start") => {
                    send(
                        json!({"id": frame["id"], "result": {"session": {"sessionId": "sess-1"}}}),
                    );
                }
                Some("turn/start") => {
                    send(json!({"id": frame["id"], "result": {"turnId": "turn-1"}}));
                    // The first turn runs until it is stopped.
                    if frame["params"]["input"][0]["text"] == "again" {
                        completed(send);
                    }
                }
                Some("session/contextUsage") => send(json!({"id": frame["id"],
                    "result": {"windowTokens": 1_000_000, "usedTokens": 5_000}})),
                Some("turn/interrupt") => notify(
                    send,
                    "turn/completed",
                    json!({"turnId": "turn-1", "terminal": "interrupted"}),
                ),
                _ => {}
            }
        }));
        let driver = MuseDriver::with_launcher(Arc::clone(&host.launcher));
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let running = session.send("work", "").expect("turn");
        // The answer arrives while the turn is under way.
        let heard = running
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("an event");
        assert_eq!(heard, Event::Window(1_000_000));
        assert_eq!(
            host.frames("session/contextUsage")[0]["params"]["sessionId"],
            "sess-1"
        );
        running.control.interrupt().expect("asked to stop");
        collect(&running.events);

        // Not asked again, and said with the next turn all the same.
        let events = collect(&session.send("again", "").expect("turn").events);
        assert_eq!(events.first(), Some(&Event::Window(1_000_000)));
        assert!(matches!(events.last(), Some(Event::Finished(_))));
        assert_eq!(host.frames("session/contextUsage").len(), 1);

        // Wherever in the answer the counts are, and nothing from a host
        // that gives none.
        assert_eq!(
            context_window(&json!({"usage": {"windowTokens": 200_000}})),
            Some(200_000)
        );
        assert_eq!(context_window(&json!({"windowTokens": 0})), None);
        assert_eq!(context_window(&json!({})), None);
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
                    json!({"id": frame["id"], "result": {"commandId": frame["params"]["commandId"]}}),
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
            "Muse Code compacted its context.".to_owned()
        )));
        // Asked for: the compaction is the whole of what runs, and its end.
        let running = session.compact("").expect("asked").expect("it can");
        let events = collect(&running.events);
        assert_eq!(
            host.frames("session/compact")[0]["params"]["sessionId"],
            "sess-1"
        );
        assert!(events.contains(&Event::Notice(
            "Muse Code compacted its context.".to_owned()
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
}
