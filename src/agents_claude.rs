//! Claude Code as a driven agent ([`crate::agents`]).
//!
//! GoshCoder runs the `claude` program the user installed, as it is, in the
//! non-interactive mode Anthropic documents for use from other programs
//! (<https://code.claude.com/docs/en/headless>):
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//! ```
//!
//! A message is one line of JSON on its standard input; what it says and
//! does comes back as lines of JSON on its standard output. Claude Code runs
//! its own loop with its own tools, permission rules and settings, and signs
//! in by itself: GoshCoder does not read, hold or pass on its credential,
//! does not remove or restrict any way it has of signing in, and passes the
//! environment through unchanged. (That includes `ANTHROPIC_API_KEY` and the
//! other variables that make a non-interactive run bill something other than
//! the user's plan; [`BILLING_ENVIRONMENT`] is how GoshCoder tells the user
//! which it will be.)
//!
//! Anthropic's terms for this are on
//! <https://code.claude.com/docs/en/legal-and-compliance>: a product may run
//! Claude Code provided the binary is unmodified, each user signs in with
//! their own credentials and is billed under their own agreement, and the
//! product's maker has agreed to Anthropic's Commercial Terms of Service.
//! The name is Anthropic's; GoshCoder says that it runs Claude Code and
//! names nothing of its own after it.
//!
//! Permission prompts come back through the documented
//! `--permission-prompt-tool`: a tool on an MCP server the run loads, here
//! GoshCoder's own helper ([`crate::agents_relay`]), which asks the user in
//! GoshCoder and answers `{"behavior":"allow"}` or
//! `{"behavior":"deny","message":…}`. A question Claude Code puts to the
//! user (`AskUserQuestion`) arrives the same way and is answered as the
//! Agent SDK documents, with the answers in `updatedInput`.
//!
//! A consultation gets only the tools that read (`--tools
//! "Read,Glob,Grep"`, no MCP tools) and no prompt tool, so there is nothing
//! it can change and nothing it can ask.
//!
//! What the documentation leaves open, and what is done about it:
//!
//! - the arguments the permission tool is called with are not listed, so
//!   they are read by the names the Agent SDK uses (`tool_name`, `input`,
//!   `tool_use_id`) and shown whole when they are not there;
//! - there is no documented message that stops a turn, so a turn is stopped
//!   with the interrupt signal the documentation names (and, where a signal
//!   cannot be sent, by ending the process), and the session is resumed
//!   with `--resume` for the next message;
//! - a message sent while a turn runs may or may not get an end of its own,
//!   so one is only ever sent between turns.

use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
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
        self, Activity, AllowanceKind, AllowanceSlot, AllowanceSnapshot, AllowanceWindow, Answer,
        Ask, AskKind, Choice, ContextOccupancy, ContextUsage, Control, DEFAULT_ALLOWANCE_STALE_MS,
        Driver, Event, Failure, FailureKind, Finish, LiveContext, ModelIdentitySource, Outcome,
        Permissions, Question, Reply, ResolvedAgentIdentity, Role, Running, Session, SessionTokens,
        Spec, ToolEnd, ToolStart, bump_model_identity_revision, normalize_requested_model_key,
        now_epoch_ms, resolve_agent_model_identity,
    },
    agents_relay::{self, Asked, Relay, Respond},
    agents_rpc::{lock, text},
    llm,
};

pub const PROVIDER_ID: &str = "claude-code";
/// The prefix Claude Code's tool calls are recorded under.
pub const PREFIX: &str = "claude_";
/// Overrides where the `claude` program is looked for.
pub const BINARY_ENVIRONMENT: &str = "GOSHCODER_CLAUDE_BIN";
/// Variables that make a non-interactive Claude Code run bill something
/// other than the account it is signed in to, in its order of precedence
/// (<https://code.claude.com/docs/en/authentication>).
pub const BILLING_ENVIRONMENT: [&str; 5] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
];

const NAME: &str = "Claude Code";
/// What a consultation may use: nothing that writes, runs or reaches out.
const READING_TOOLS: &str = "Read,Glob,Grep";
const STDERR_TAIL: usize = 12;
/// Lines of a proposed change shown with the request to allow it.
const PREVIEW_LINES: usize = 40;
/// An input larger than this is not sent back with an approval.
const ECHOED_INPUT: usize = 20_000;

const NOT_INSTALLED: &str = "Claude Code is not installed, or `claude` is not on PATH. Install it from https://code.claude.com/docs/en/setup, run `claude` once and sign in, then try again.";
const SIGNED_OUT: &str = "Claude Code is not signed in. Run `claude` in a terminal and sign in there (`/login`), then send the message again.";

/// Where the `claude` program is: the override, else the first on `PATH`,
/// else where its installer puts it.
pub fn find_binary(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let mut usual = Vec::new();
    if let Some(home) = ["HOME", "USERPROFILE"]
        .iter()
        .find_map(|name| lookup(name).filter(|value| !value.trim().is_empty()))
    {
        let home = PathBuf::from(home);
        let name = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
        usual.push(home.join(".local").join("bin").join(name));
        usual.push(home.join(".claude").join("local").join(name));
    }
    agents::find_program("claude", BINARY_ENVIRONMENT, &usual, &lookup)
}

// ---------------------------------------------------------------------------
// Starting the program

/// What a run is started with.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub arguments: Vec<String>,
    pub cwd: PathBuf,
}

/// A started run.
pub struct Started {
    pub input: Box<dyn Write + Send>,
    pub output: Box<dyn std::io::Read + Send>,
    pub errors: Option<Box<dyn std::io::Read + Send>>,
    pub child: Option<Child>,
    /// Asks the run to end its turn and stay; `false` when it cannot be
    /// asked and has to be ended instead.
    pub interrupt: Box<dyn Fn() -> bool + Send + Sync>,
}

pub type Launcher = Arc<dyn Fn(&Launch) -> Result<Started, Failure> + Send + Sync>;

fn spawn(binary: &Path, launch: &Launch) -> Result<Started, Failure> {
    let mut command = Command::new(binary);
    command
        .args(&launch.arguments)
        .current_dir(&launch.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::detach_console(&mut command);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new(FailureKind::NotInstalled, NOT_INSTALLED)
        } else {
            Failure::other(format!(
                "{NAME} could not be started ({}): {error}",
                binary.display()
            ))
        }
    })?;
    let input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    let errors = child.stderr.take().expect("piped stderr");
    let process_id = child.id();
    Ok(Started {
        input: Box::new(input),
        output: Box::new(output),
        errors: Some(Box::new(errors)),
        child: Some(child),
        interrupt: Box::new(move || crate::process::interrupt(process_id)),
    })
}

/// One running `claude -p`.
struct Process {
    input: Mutex<Box<dyn Write + Send>>,
    alive: AtomicBool,
    child: Mutex<Option<Child>>,
    interrupt: Box<dyn Fn() -> bool + Send + Sync>,
    /// The reasoning level it was started with.
    effort: String,
}

impl Process {
    fn write(&self, line: &Value) -> Result<(), Failure> {
        let mut text = line.to_string();
        text.push('\n');
        let mut input = lock(&self.input);
        input
            .write_all(text.as_bytes())
            .and_then(|()| input.flush())
            .map_err(|error| Failure::other(format!("{NAME} is not listening: {error}")))
    }

    /// Closing its input is how a run is asked to finish; one that stays is
    /// ended.
    fn stop(&self, grace: Duration) {
        self.alive.store(false, Ordering::Release);
        if let Some(mut child) = lock(&self.child).take() {
            thread::spawn(move || {
                let step = Duration::from_millis(50);
                let mut waited = Duration::ZERO;
                while waited < grace {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    thread::sleep(step);
                    waited += step;
                }
                // An npm install is a `.cmd` shim: ending only the child would
                // leave the agent itself at work.
                crate::tools::kill_process_tree(&mut child);
                let _ = child.wait();
            });
        }
        // Last: a write the agent never reads holds this lock until the
        // process is gone.
        *lock(&self.input) = Box::new(std::io::sink());
    }
}

// ---------------------------------------------------------------------------
// One session's view of the output

/// A request for the user that waits for its answer.
struct Pending {
    respond: Respond,
    /// The tool's input, sent back with an approval.
    input: Value,
}

#[derive(Default)]
struct Fold {
    events: Option<Sender<Event>>,
    interrupted: bool,
    /// The response being streamed: its id, and the text and reasoning its
    /// deltas carried, with how much of each a whole block has accounted
    /// for.
    message: String,
    text: String,
    text_done: usize,
    thinking: String,
    thinking_done: usize,
    /// Whether an earlier response of this turn produced text, and whether
    /// this one has.
    spoke: bool,
    speaking: bool,
    /// Tool calls announced, and for an edit what it changes.
    tools: BTreeMap<String, String>,
    /// Tool call IDs explicitly launched in the background (`run_in_background`).
    background_tools: std::collections::BTreeSet<String>,
    /// Claude Code external background `task_id` -> originating `tool_use_id`.
    external_task_calls: BTreeMap<String, String>,
    /// External `task_id`s whose `task_notification` was already emitted.
    completed_external_tasks: std::collections::BTreeSet<String>,
    pending: BTreeMap<String, Pending>,
    /// The asks' ids by the relay's number for them.
    asked: BTreeMap<u64, String>,
    /// The last response's token counts.
    usage: llm::Usage,
}

/// Verified runtime model and effort observed from Claude Code's stream-json frames.
#[derive(Default)]
struct ClaudeRuntimeIdentity {
    by_requested: BTreeMap<String, String>,
    effort_by_requested: BTreeMap<String, String>,
}

impl ClaudeRuntimeIdentity {
    fn record_model(&mut self, requested_key: &str, model: &str) -> bool {
        let clean = model.trim();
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

    fn record_effort(&mut self, requested_key: &str, effort: &str) -> bool {
        let clean = effort.trim();
        if clean.is_empty() {
            return false;
        }
        if self
            .effort_by_requested
            .get(requested_key)
            .map(String::as_str)
            == Some(clean)
        {
            return false;
        }
        self.effort_by_requested
            .insert(requested_key.to_owned(), clean.to_owned());
        true
    }
}

struct Shared {
    /// Claude Code's id for the session.
    session: Mutex<String>,
    requested_key: String,
    cwd: PathBuf,
    fold: Mutex<Fold>,
    context: Mutex<ContextUsage>,
    allowance: Arc<AllowanceSlot>,
    runtime_identity: Arc<Mutex<ClaudeRuntimeIdentity>>,
    /// Whether Claude Code has the session: it has said so, or ended a turn
    /// in it.
    known: AtomicBool,
    /// What it wrote that was not a line of JSON, and its standard error.
    noise: Mutex<VecDeque<String>>,
    /// Which run of the program is the session's now. A run that was
    /// replaced (for another level of reasoning or of permissions) may
    /// still be on its way out; what it says and its ending are not the
    /// session's any more.
    run: AtomicU64,
}

impl LiveContext for Shared {
    fn context(&self) -> ContextUsage {
        *lock(&self.context)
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
        }
    }

    fn note(&self, line: String) {
        let mut noise = lock(&self.noise);
        if noise.len() >= STDERR_TAIL {
            noise.pop_front();
        }
        noise.push_back(line);
    }

    fn noise(&self) -> String {
        lock(&self.noise)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn record_runtime_model(&self, model: &str) {
        if lock(&self.runtime_identity).record_model(&self.requested_key, model) {
            bump_model_identity_revision();
        }
    }

    fn record_runtime_effort(&self, effort: &str) {
        if lock(&self.runtime_identity).record_effort(&self.requested_key, effort) {
            bump_model_identity_revision();
        }
    }

    fn line(&self, line: &Value) {
        // What a subagent says and does is inside the call that started it.
        let nested = line
            .get("parent_tool_use_id")
            .is_some_and(|parent| !parent.is_null());
        match text(Some(line), "type").as_str() {
            "system" => match text(Some(line), "subtype").as_str() {
                "init" => {
                    let session = text(Some(line), "session_id");
                    if !session.is_empty() {
                        *lock(&self.session) = session;
                    }
                    let model = text(Some(line), "model");
                    if !model.is_empty() {
                        self.record_runtime_model(&model);
                    }
                    let effort = [text(Some(line), "effort"), text(Some(line), "effortLevel")]
                        .into_iter()
                        .find(|e| !e.is_empty());
                    if let Some(effort) = effort {
                        self.record_runtime_effort(&effort);
                    }
                    self.known.store(true, Ordering::Release);
                }
                // Claude Code summarised its own context to make room.
                "compact_boundary" => {
                    let before = line
                        .get("compact_metadata")
                        .and_then(|metadata| metadata.get("pre_tokens"))
                        .and_then(Value::as_u64);
                    lock(&self.fold).usage = llm::Usage::default();
                    let snapshot = {
                        let mut ctx = lock(&self.context);
                        ctx.occupancy = ContextOccupancy::UnknownAfterCompaction;
                        *ctx
                    };
                    self.emit(Event::Context(snapshot));
                    self.emit(Event::Notice(match before {
                        Some(tokens) => {
                            format!("{NAME} compacted its context, which held {tokens} tokens.")
                        }
                        None => format!("{NAME} compacted its context."),
                    }));
                }
                "task_started" => {
                    let task_id = text(Some(line), "task_id");
                    let call_id = text(Some(line), "tool_use_id");
                    if !task_id.is_empty() && !call_id.is_empty() {
                        lock(&self.fold)
                            .external_task_calls
                            .insert(task_id, call_id);
                    }
                }
                "task_notification" => {
                    let task_id = text(Some(line), "task_id");
                    let mut call_id = text(Some(line), "tool_use_id");
                    let status = text(Some(line), "status").to_ascii_lowercase();
                    let output_file = text(Some(line), "output_file");
                    let summary = text(Some(line), "summary");
                    let should_emit = {
                        let mut fold = lock(&self.fold);
                        if call_id.is_empty() && !task_id.is_empty() {
                            call_id = fold
                                .external_task_calls
                                .get(&task_id)
                                .cloned()
                                .unwrap_or_default();
                        }
                        if !task_id.is_empty() {
                            fold.completed_external_tasks.insert(task_id.clone())
                        } else {
                            true
                        }
                    };
                    if should_emit && !call_id.is_empty() {
                        let mut cancelled = matches!(
                            status.as_str(),
                            "stopped" | "killed" | "cancelled" | "canceled"
                        );
                        // Fail closed: ONLY explicit `status == "completed"` can succeed;
                        // `failed`, `error`, `timed_out`, `timeout`, `interrupted`, `aborted`,
                        // or empty/unknown non-cancelled statuses MUST fail closed.
                        let mut is_error = !cancelled && status != "completed";
                        let mut output = String::new();
                        if !output_file.is_empty() {
                            match crate::background::inspect_external_task_output(
                                Path::new(&output_file),
                                std::time::Duration::from_secs(30),
                            ) {
                                crate::background::ExternalOutputEvidence::Exited {
                                    exit_code,
                                    output_tail,
                                    has_failure_markers,
                                } => {
                                    if exit_code != 0 || has_failure_markers {
                                        is_error = true;
                                    }
                                    output = output_tail;
                                }
                                crate::background::ExternalOutputEvidence::Cancelled { marker } => {
                                    cancelled = true;
                                    is_error = false;
                                    output = marker;
                                }
                                crate::background::ExternalOutputEvidence::ActiveWithoutTerminal {
                                    ..
                                } => {
                                    if let Some(tail) = crate::background::read_file_tail_bounded(
                                        Path::new(&output_file),
                                        16 * 1024,
                                    ) {
                                        if crate::background::is_cancelled_output_marker(&tail) {
                                            cancelled = true;
                                            is_error = false;
                                        } else if crate::advisor_policy::output_reports_failure(
                                            &tail,
                                        ) {
                                            is_error = true;
                                        }
                                        output = tail;
                                    }
                                }
                                crate::background::ExternalOutputEvidence::Missing => {}
                            }
                        }
                        if cancelled && !crate::background::is_cancelled_output_marker(&output) {
                            if !output.is_empty() {
                                output.push('\n');
                            }
                            output.push_str("[killed]");
                        } else if output.is_empty() && !summary.is_empty() {
                            output = summary;
                        }
                        self.emit(Event::BackgroundFinished(ToolEnd {
                            id: call_id,
                            output,
                            is_error,
                            background: false,
                            diff: String::new(),
                        }));
                    }
                }
                _ => {}
            },
            "rate_limit_event" => {
                if let Some((snapshot, replace_all)) =
                    parse_claude_rate_limit_event(line, now_epoch_ms())
                {
                    if replace_all {
                        self.allowance.set(snapshot);
                    } else {
                        self.allowance.update(|slot| {
                            merge_claude_allowance(slot, snapshot.clone());
                        });
                    }
                }
            }
            "stream_event" if !nested => self.streamed(line.get("event")),
            "assistant" if !nested => self.said(line.get("message")),
            "user" if !nested => self.returned(line.get("message")),
            "result" => self.ended(line),
            _ => {}
        }
    }

    /// One event of the response as the model produces it.
    fn streamed(&self, event: Option<&Value>) {
        let produced = {
            let mut fold = lock(&self.fold);
            match text(event, "type").as_str() {
                "message_start" => {
                    let msg = event.and_then(|event| event.get("message"));
                    let model = text(msg, "model");
                    if !model.is_empty() {
                        self.record_runtime_model(&model);
                    }
                    fold.message = text(msg, "id");
                    fold.text.clear();
                    fold.text_done = 0;
                    fold.thinking.clear();
                    fold.thinking_done = 0;
                    fold.speaking = false;
                    None
                }
                "content_block_delta" => {
                    let delta = event.and_then(|event| event.get("delta"));
                    match text(delta, "type").as_str() {
                        "text_delta" => {
                            let words = text(delta, "text");
                            (!words.is_empty()).then(|| {
                                let lead = fold.paragraph();
                                fold.text.push_str(&words);
                                Event::Text(format!("{lead}{words}"))
                            })
                        }
                        "thinking_delta" => {
                            let words = text(delta, "thinking");
                            (!words.is_empty()).then(|| {
                                fold.thinking.push_str(&words);
                                Event::Thinking(words)
                            })
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        if let Some(event) = produced {
            self.emit(event);
        }
    }

    /// A whole block of the response: text and reasoning the deltas did not
    /// carry, and tool calls.
    fn said(&self, message: Option<&Value>) {
        let model = text(message, "model");
        if !model.is_empty() {
            self.record_runtime_model(&model);
        }
        let id = text(message, "id");
        let mut events = Vec::new();
        {
            let mut fold = lock(&self.fold);
            if fold.message != id {
                // A response that was not streamed.
                fold.message.clone_from(&id);
                fold.text.clear();
                fold.text_done = 0;
                fold.thinking.clear();
                fold.thinking_done = 0;
                fold.speaking = false;
            }
            if let Some(usage) = message.and_then(|message| message.get("usage")) {
                let u = usage_of(usage);
                let active_context = u
                    .input
                    .saturating_add(u.cache_read)
                    .saturating_add(u.cache_write);
                fold.usage = u;
                if active_context > 0 {
                    let snapshot = {
                        let mut ctx = lock(&self.context);
                        ctx.occupancy = ContextOccupancy::Measured(active_context);
                        *ctx
                    };
                    events.push(Event::Context(snapshot));
                }
            }
            for block in message
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match text(Some(block), "type").as_str() {
                    "text" => {
                        let whole = text(Some(block), "text");
                        let fold = &mut *fold;
                        let rest = remainder(&fold.text, &mut fold.text_done, &whole);
                        if !rest.is_empty() {
                            let lead = fold.paragraph();
                            events.push(Event::Text(format!("{lead}{rest}")));
                        }
                    }
                    "thinking" => {
                        let whole = text(Some(block), "thinking");
                        let fold = &mut *fold;
                        let rest = remainder(&fold.thinking, &mut fold.thinking_done, &whole);
                        if !rest.is_empty() {
                            events.push(Event::Thinking(rest));
                        }
                    }
                    "tool_use" => {
                        let call = text(Some(block), "id");
                        if call.is_empty() || fold.tools.contains_key(&call) {
                            continue;
                        }
                        let is_bg =
                            block
                                .get("input")
                                .and_then(Value::as_object)
                                .is_some_and(|inp| {
                                    inp.get("run_in_background").and_then(Value::as_bool)
                                        == Some(true)
                                        || inp.get("runInBackground").and_then(Value::as_bool)
                                            == Some(true)
                                        || inp.get("background").and_then(Value::as_bool)
                                            == Some(true)
                                });
                        if is_bg {
                            fold.background_tools.insert(call.clone());
                        }
                        let start = tool_start(&call, block);
                        fold.tools.insert(call, change_of(&start));
                        events.push(Event::ToolStarted(start));
                    }
                    _ => {}
                }
            }
        }
        for event in events {
            self.emit(event);
        }
    }

    /// The results of tool calls, which come back as a user message.
    fn returned(&self, message: Option<&Value>) {
        let mut events = Vec::new();
        {
            let mut fold = lock(&self.fold);
            for block in message
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if text(Some(block), "type") != "tool_result" {
                    continue;
                }
                let call = text(Some(block), "tool_use_id");
                let Some(change) = fold.tools.get_mut(&call) else {
                    continue;
                };
                let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
                let output = match block.get("content") {
                    Some(Value::String(words)) => words.clone(),
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .map(|part| text(Some(part), "text"))
                        .filter(|words| !words.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                let diff = if is_error {
                    String::new()
                } else {
                    std::mem::take(change)
                };
                let background = !is_error && fold.background_tools.remove(&call);
                if background {
                    let (ext_id, _) = crate::background::parse_claude_background_launch(&output);
                    if let Some(tid) = ext_id {
                        fold.external_task_calls.insert(tid, call.clone());
                    }
                }
                events.push(Event::ToolFinished(ToolEnd {
                    id: call,
                    output,
                    is_error,
                    background,
                    diff,
                }));
            }
        }
        for event in events {
            self.emit(event);
        }
    }

    /// The end of a turn.
    fn ended(&self, line: &Value) {
        self.known.store(true, Ordering::Release);
        let session = text(Some(line), "session_id");
        if !session.is_empty() {
            *lock(&self.session) = session;
        }
        if let Some(primary) = primary_model_from_usage(line) {
            self.record_runtime_model(&primary);
        }
        let (interrupted, mut usage) = {
            let fold = lock(&self.fold);
            (fold.interrupted, fold.usage.clone())
        };
        if usage.total_tokens == 0
            && let Some(counted) = line.get("usage")
        {
            usage = usage_of(counted);
        }
        let words = text(Some(line), "result");
        let failed = line.get("is_error").and_then(Value::as_bool) == Some(true);
        let subtype = text(Some(line), "subtype");
        let mut notice = None;
        let outcome = if interrupted {
            Outcome::Cancelled
        } else if subtype == "error_max_turns" {
            notice = Some(format!(
                "{NAME} stopped at its limit of steps for one turn. Send \"continue\" to go on."
            ));
            Outcome::Completed
        } else if failed || subtype.starts_with("error") {
            Outcome::Failed(failure_of(&if words.is_empty() {
                self.noise()
            } else {
                words
            }))
        } else {
            Outcome::Completed
        };
        if let Some(notice) = notice {
            self.emit(Event::Notice(notice));
        }
        if let Some(window) = context_window(line) {
            {
                let mut ctx = lock(&self.context);
                ctx.window = Some(window);
            }
            self.emit(Event::Window(window));
        }
        if let Some(tokens) = claude_session_tokens(line) {
            self.emit(Event::SessionTokens(tokens));
        }
        self.abandon_requests("The turn is over.");
        self.emit(Event::Finished(Finish { outcome, usage }));
    }

    /// The program ended.
    fn exited(&self) {
        let (open, interrupted) = {
            let fold = lock(&self.fold);
            (fold.events.is_some(), fold.interrupted)
        };
        if !open {
            return;
        }
        self.abandon_requests("The turn is over.");
        let outcome = if interrupted {
            Outcome::Cancelled
        } else {
            let noise = self.noise();
            Outcome::Failed(if noise.trim().is_empty() {
                Failure::other(format!("{NAME} stopped running."))
            } else {
                failure_of(&noise)
            })
        };
        self.emit(Event::Finished(Finish {
            outcome,
            usage: llm::Usage::default(),
        }));
    }

    /// Every request still open is refused and withdrawn.
    fn abandon_requests(&self, reason: &str) {
        let pending = {
            let mut fold = lock(&self.fold);
            fold.asked.clear();
            std::mem::take(&mut fold.pending)
        };
        for (ask, pending) in pending {
            (pending.respond)(json!({"behavior": "deny", "message": reason}));
            self.emit(Event::Settled { id: ask });
        }
    }
}

impl Fold {
    /// What goes before the first text of a response that follows another's.
    fn paragraph(&mut self) -> &'static str {
        let lead = if self.spoke && !self.speaking {
            "\n\n"
        } else {
            ""
        };
        self.spoke = true;
        self.speaking = true;
        lead
    }
}

/// The part of `whole` the deltas have not carried yet, given what they
/// carried (`streamed`) and how much of that earlier blocks accounted for.
fn remainder(streamed: &str, done: &mut usize, whole: &str) -> String {
    let unclaimed = streamed.get(*done..).unwrap_or_default();
    if unclaimed.starts_with(whole) {
        *done += whole.len();
        return String::new();
    }
    // The deltas carried the beginning of it, or nothing.
    *done = streamed.len();
    whole
        .strip_prefix(unclaimed)
        .unwrap_or(if unclaimed.is_empty() { whole } else { "" })
        .to_owned()
}

/// What a user message carries on Claude Code's input: its words alone, or
/// with pictures the content blocks of the Messages API, pictures first.
fn user_content(message: &str, images: &[llm::ImageContent]) -> Value {
    if images.is_empty() {
        return json!(message);
    }
    let mut blocks = images
        .iter()
        .map(|image| {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": image.mime_type,
                    "data": image.data,
                },
            })
        })
        .collect::<Vec<_>>();
    if !message.is_empty() {
        blocks.push(json!({"type": "text", "text": message}));
    }
    Value::Array(blocks)
}

/// The context size of the model that did the turn's work, from the
/// result's `modelUsage`: the model that wrote the most, where a smaller
/// one helped on the side.
fn context_window(result: &Value) -> Option<u64> {
    let count = |model: &Value, name: &str| model.get(name).and_then(Value::as_u64).unwrap_or(0);
    result
        .get("modelUsage")
        .and_then(Value::as_object)?
        .values()
        .filter(|model| count(model, "contextWindow") > 0)
        .max_by_key(|model| (count(model, "outputTokens"), count(model, "contextWindow")))
        .map(|model| count(model, "contextWindow"))
}

fn usage_of(usage: &Value) -> llm::Usage {
    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    let input = count("input_tokens");
    let output = count("output_tokens");
    let read = count("cache_read_input_tokens");
    let written = count("cache_creation_input_tokens");
    llm::Usage {
        input,
        output,
        cache_read: read,
        cache_write: written,
        total_tokens: input + output + read + written,
        ..llm::Usage::default()
    }
}

/// What a failure is, read from what Claude Code says about it: the
/// messages are the ones its error reference lists.
fn failure_of(words: &str) -> Failure {
    let lower = words.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if has(&["no conversation found with session id"]) {
        return Failure::new(
            FailureKind::NoSession,
            format!("{NAME} no longer has that session."),
        );
    }
    if has(&[
        "not logged in",
        "please run /login",
        "failed to authenticate",
        "authentication_failed",
        "oauth session expired",
    ]) {
        return Failure::new(FailureKind::SignedOut, SIGNED_OUT);
    }
    if has(&[
        "you've hit your",
        "usage limit",
        "spend limit",
        "credit balance",
    ]) {
        return Failure::new(
            FailureKind::Quota,
            format!(
                "{NAME}'s usage allowance is used up. GoshCoder does not switch to another account or to pay-as-you-go on its own. ({})",
                words.trim()
            ),
        );
    }
    if words.trim().is_empty() {
        Failure::other(format!("{NAME} failed without saying why."))
    } else {
        Failure::other(format!("{NAME}: {}", words.trim()))
    }
}

fn input_text(input: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        input
            .get(*name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// What one of Claude Code's tools does, by the tool's name.
fn activity_of(tool: &str, input: &Value) -> Activity {
    let path = input_text(input, &["file_path", "notebook_path", "path"]);
    match tool {
        "Bash" => input_text(input, &["command"])
            .map_or(Activity::Other, |command| Activity::Shell { command }),
        "Edit" | "MultiEdit" | "NotebookEdit" => {
            path.map_or(Activity::Other, |path| Activity::Edit { path })
        }
        "Write" => path.map_or(Activity::Other, |path| Activity::Write { path }),
        "Read" => path.map_or(Activity::Other, |path| Activity::Read { path }),
        "Grep" | "Glob" => input_text(input, &["pattern"])
            .map_or(Activity::Other, |pattern| Activity::Search { pattern }),
        other => {
            let arguments = input
                .as_object()
                .map(|object| object.clone().into_iter().collect())
                .unwrap_or_default();
            agents::classify(other, &arguments)
        }
    }
}

fn tool_start(id: &str, block: &Value) -> ToolStart {
    let name = text(Some(block), "name");
    let mut input = block.get("input").cloned().unwrap_or(Value::Null);
    // A question is shown by what it asks, not by its form.
    if name == "AskUserQuestion" {
        let asked = input
            .get("questions")
            .and_then(Value::as_array)
            .map(|questions| {
                questions
                    .iter()
                    .map(|question| text(Some(question), "question"))
                    .filter(|question| !question.is_empty())
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        input = json!({"question": asked});
    }
    ToolStart {
        id: id.to_owned(),
        activity: activity_of(&name, &input),
        label: input_text(&input, &["description"]).unwrap_or_default(),
        arguments: input
            .as_object()
            .map(|object| object.clone().into_iter().collect())
            .unwrap_or_default(),
        name,
    }
}

/// What an edit changes, as a diff, from the text it replaces.
fn change_of(start: &ToolStart) -> String {
    let argument = |name: &str| start.arguments.get(name).and_then(Value::as_str);
    match (argument("old_string"), argument("new_string")) {
        (Some(old), Some(new)) => agents::line_diff(old, new),
        _ => String::new(),
    }
}

/// A request for permission, in words.
fn approval(tool: &str, input: &Value, cwd: &Path) -> (String, String) {
    let path = || {
        input_text(input, &["file_path", "notebook_path", "path"])
            .map(|path| agents::workspace_path(&path, cwd))
            .unwrap_or_default()
    };
    match tool {
        "Bash" => (
            "Run this command?".to_owned(),
            input_text(input, &["command"]).unwrap_or_default(),
        ),
        "Edit" | "MultiEdit" | "NotebookEdit" => {
            let change = match (
                input.get("old_string").and_then(Value::as_str),
                input.get("new_string").and_then(Value::as_str),
            ) {
                (Some(old), Some(new)) => {
                    agents::clip_lines(&agents::line_diff(old, new), PREVIEW_LINES)
                }
                _ => String::new(),
            };
            let detail = if change.is_empty() {
                path()
            } else {
                format!("{}\n\n{change}", path())
            };
            ("Change this file?".to_owned(), detail)
        }
        "Write" => ("Write this file?".to_owned(), path()),
        "Read" => ("Read this file?".to_owned(), path()),
        "WebFetch" => (
            "Fetch this address?".to_owned(),
            input_text(input, &["url"]).unwrap_or_default(),
        ),
        "WebSearch" => (
            "Search the web for this?".to_owned(),
            input_text(input, &["query"]).unwrap_or_default(),
        ),
        other => {
            let what = if other.is_empty() { "this" } else { other };
            let detail = match input {
                Value::Null => String::new(),
                input => serde_json::to_string_pretty(input).unwrap_or_default(),
            };
            (format!("Allow {what}?"), detail)
        }
    }
}

impl Asked for Shared {
    fn ask(&self, number: u64, request: &Value, respond: Respond) {
        // The names the Agent SDK gives these; a request that has none of
        // them is shown as it came.
        let named = |names: &[&str]| names.iter().find_map(|name| request.get(*name));
        let tool = named(&["tool_name", "toolName", "name"])
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let input = named(&["input", "tool_input", "arguments"]).cloned();
        let call = named(&["tool_use_id", "toolUseId"])
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = format!("permission-{number}");
        let shown = input.clone().unwrap_or_else(|| request.clone());
        let questions = (tool == "AskUserQuestion")
            .then(|| shown.get("questions").and_then(Value::as_array))
            .flatten();
        let (title, detail, kind) = match questions {
            Some(questions) => (
                "A question".to_owned(),
                String::new(),
                AskKind::Questions(
                    questions
                        .iter()
                        .map(|question| {
                            let words = text(Some(question), "question");
                            Question {
                                // Answers are keyed by the question's text.
                                id: words.clone(),
                                header: text(Some(question), "header"),
                                text: words,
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
                                multiple: question.get("multiSelect").and_then(Value::as_bool)
                                    == Some(true),
                            }
                        })
                        .collect(),
                ),
            ),
            None => {
                let (title, detail) = approval(&tool, &shown, &self.cwd);
                let choices = vec![
                    Choice {
                        id: "allow".to_owned(),
                        label: "Allow".to_owned(),
                        allows: true,
                        ..Choice::default()
                    },
                    Choice {
                        id: "deny".to_owned(),
                        label: "Deny".to_owned(),
                        allows: false,
                        note: String::new(),
                        takes_feedback: true,
                    },
                ];
                (title, detail, AskKind::Approval(choices))
            }
        };
        {
            let mut fold = lock(&self.fold);
            // Nobody is in a turn to be asked.
            if fold.events.is_none() {
                drop(fold);
                respond(json!({"behavior": "deny", "message": "Nobody is there to allow this."}));
                return;
            }
            fold.asked.insert(number, id.clone());
            fold.pending.insert(
                id.clone(),
                Pending {
                    respond,
                    input: input.unwrap_or(Value::Null),
                },
            );
        }
        self.emit(Event::Asked(Ask {
            id,
            tool: Some(call).filter(|call| !call.is_empty()),
            title,
            detail,
            kind,
            token: Value::Null,
        }));
    }

    fn cancel(&self, number: u64) {
        let withdrawn = {
            let mut fold = lock(&self.fold);
            fold.asked.remove(&number).inspect(|id| {
                fold.pending.remove(id);
            })
        };
        if let Some(id) = withdrawn {
            self.emit(Event::Settled { id });
        }
    }
}

// ---------------------------------------------------------------------------
// Driver, session and control

/// Parses Claude Code's official `rate_limit_event` stream-json frame into an
/// [`AllowanceSnapshot`] and a flag indicating whether the frame contains the
/// complete window array (`true`) or a single incremental window update (`false`).
/// Supports both flat `rate_limit_info` fields and `unifiedWindows` / `windows`
/// arrays without fabricating missing values.
fn parse_claude_rate_limit_event(line: &Value, now_ms: i64) -> Option<(AllowanceSnapshot, bool)> {
    let info = line.get("rate_limit_info").unwrap_or(line);
    if !info.is_object() {
        return None;
    }
    let map_type = |raw: &str| -> (String, Option<String>) {
        match raw {
            "five_hour" | "5h" => ("5h".to_owned(), None),
            "seven_day" | "7d" => ("7d".to_owned(), None),
            "seven_day_opus" => ("7d".to_owned(), Some("Opus".to_owned())),
            "seven_day_sonnet" => ("7d".to_owned(), Some("Sonnet".to_owned())),
            "seven_day_haiku" => ("7d".to_owned(), Some("Haiku".to_owned())),
            "overage" => ("overage".to_owned(), None),
            "" => ("limit".to_owned(), None),
            other => {
                if let Some(model) = other.strip_prefix("seven_day_") {
                    let pretty = capitalize_pool_label(model);
                    ("7d".to_owned(), Some(pretty))
                } else if let Some(model) = other.strip_prefix("five_hour_") {
                    let pretty = capitalize_pool_label(model);
                    ("5h".to_owned(), Some(pretty))
                } else {
                    (other.replace('_', " "), None)
                }
            }
        }
    };
    let normalize_pct = |raw: f64| -> f64 {
        if (0.0..=1.0).contains(&raw) {
            raw * 100.0
        } else {
            raw.clamp(0.0, 100.0)
        }
    };
    let mut windows = Vec::new();
    let parse_entry = |entry: &Value| -> Option<AllowanceWindow> {
        let (label, inferred_pool) = map_type(&text(Some(entry), "rateLimitType"));
        let explicit_pool = ["pool", "model", "modelId"]
            .into_iter()
            .find_map(|k| entry.get(k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let pool = explicit_pool.or(inferred_pool);
        let status = text(Some(entry), "status");
        let rate_limited = matches!(status.as_str(), "rejected" | "rate_limited" | "exhausted");
        let reset_val = entry.get("resetsAt").or_else(|| entry.get("resets_at"));
        let resets_at = reset_val.and_then(|v| AllowanceSnapshot::format_reset_value(v, now_ms));
        let resets_at_ms = reset_val.and_then(AllowanceSnapshot::parse_reset_ms);
        if let Some(util) = entry
            .get("utilization")
            .or_else(|| entry.get("usedPercent"))
            .and_then(Value::as_f64)
        {
            return Some(
                AllowanceWindow::from_used_percent(
                    label,
                    normalize_pct(util),
                    resets_at,
                    rate_limited,
                )
                .with_resets_at_ms(resets_at_ms)
                .with_pool(pool),
            );
        }
        if rate_limited || resets_at.is_some() || !status.is_empty() {
            return Some(AllowanceWindow {
                label,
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

    let mut replace_all = false;
    if let Some(list) = info
        .get("unifiedWindows")
        .or_else(|| info.get("windows"))
        .and_then(Value::as_array)
    {
        replace_all = true;
        for entry in list {
            if let Some(w) = parse_entry(entry) {
                windows.push(w);
            }
        }
    }
    if windows.is_empty()
        && let Some(w) = parse_entry(info)
    {
        windows.push(w);
    }
    if windows.is_empty() {
        return None;
    }
    let status = text(Some(info), "status");
    let note = match status.as_str() {
        "allowed_warning" => Some("approaching limit".to_owned()),
        "rejected" | "rate_limited" => Some("rate limited".to_owned()),
        _ => None,
    };
    let has_percent = windows.iter().any(|w| w.remaining_percent.is_some());
    let plan = {
        let p = text(Some(info), "planType");
        (!p.is_empty()).then_some(p)
    };
    let account_id = text(Some(info), "accountId");
    let auth_scope = if !account_id.is_empty() {
        format!("agent-signin:{account_id}")
    } else {
        "agent-signin".to_owned()
    };
    Some((
        AllowanceSnapshot {
            provider: PROVIDER_ID.to_owned(),
            auth_scope,
            kind: if has_percent {
                AllowanceKind::Reported
            } else {
                AllowanceKind::RateLimits
            },
            plan_label: plan,
            windows,
            note,
            fetched_at_ms: now_ms,
            stale_after_ms: DEFAULT_ALLOWANCE_STALE_MS,
        },
        replace_all,
    ))
}

fn capitalize_pool_label(raw: &str) -> String {
    raw.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Merges an incremental single-window Claude `rate_limit_event` into the
/// existing snapshot when they share the same verified `auth_scope`, preserving
/// sibling windows (e.g. `5h` alongside `7d` and `7d` Opus) without clobbering.
fn merge_claude_allowance(slot: &mut Option<AllowanceSnapshot>, incoming: AllowanceSnapshot) {
    let Some(existing) = slot.as_mut() else {
        *slot = Some(incoming);
        return;
    };
    if existing.auth_scope != incoming.auth_scope {
        *slot = Some(incoming);
        return;
    }
    for win in incoming.windows {
        if let Some(cur) = existing
            .windows
            .iter_mut()
            .find(|w| w.label == win.label && w.pool == win.pool)
        {
            *cur = win;
        } else {
            existing.windows.push(win);
        }
    }
    if incoming.kind == AllowanceKind::Reported
        || existing
            .windows
            .iter()
            .any(|w| w.remaining_percent.is_some())
    {
        existing.kind = AllowanceKind::Reported;
    }
    if incoming.plan_label.is_some() {
        existing.plan_label = incoming.plan_label;
    }
    if incoming.note.is_some() || !existing.any_rate_limited() {
        existing.note = incoming.note;
    }
    existing.fetched_at_ms = incoming.fetched_at_ms;
    existing.stale_after_ms = incoming.stale_after_ms;
}

/// Extracts cumulative token counts from Claude Code's `result.modelUsage`
/// (summed across models in the session) when reported. Never derives cost or
/// subscription allowance from token counts.
fn claude_session_tokens(result: &Value) -> Option<SessionTokens> {
    let models = result.get("modelUsage").and_then(Value::as_object)?;
    let mut tokens = SessionTokens::default();
    for entry in models.values() {
        let count = |name: &str| entry.get(name).and_then(Value::as_u64).unwrap_or(0);
        let input = count("inputTokens");
        let output = count("outputTokens");
        let cache_read = count("cacheReadInputTokens");
        let cache_write = count("cacheCreationInputTokens");
        tokens.input = tokens.input.saturating_add(input);
        tokens.output = tokens.output.saturating_add(output);
        tokens.cache_read = tokens.cache_read.saturating_add(cache_read);
        tokens.cache_write = tokens.cache_write.saturating_add(cache_write);
        tokens.total = tokens.total.saturating_add(
            input
                .saturating_add(output)
                .saturating_add(cache_read)
                .saturating_add(cache_write),
        );
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// Identifies the primary model key from Claude Code's `result.modelUsage`
/// (choosing the model that produced the most output / primary context window,
/// rather than a smaller helper model).
fn primary_model_from_usage(result: &Value) -> Option<String> {
    let count = |model: &Value, name: &str| model.get(name).and_then(Value::as_u64).unwrap_or(0);
    result
        .get("modelUsage")
        .and_then(Value::as_object)?
        .iter()
        .filter(|(id, _)| !id.trim().is_empty())
        .max_by_key(|(_, model)| (count(model, "outputTokens"), count(model, "contextWindow")))
        .map(|(id, _)| id.clone())
}

/// Claude Code, run as `claude -p` with JSON on its standard streams.
pub struct ClaudeDriver {
    launcher: Launcher,
    /// Where permission prompts come back; none in tests that ask nothing.
    relay: Option<Arc<Relay>>,
    /// The program the helper is: this one.
    helper: PathBuf,
    /// How long a run asked to finish is given before it is ended.
    stop_grace: Duration,
    /// Cached rate-limit / utilization snapshot from official `rate_limit_event` frames.
    allowance: Arc<AllowanceSlot>,
    /// Verified runtime model and effort captured from official stream-json frames.
    runtime_identity: Arc<Mutex<ClaudeRuntimeIdentity>>,
}

impl ClaudeDriver {
    /// The driver for the `claude` program on this computer.
    pub fn new(lookup: agents::Lookup) -> Self {
        let launcher: Launcher = Arc::new(move |launch| {
            let binary = find_binary(|name| lookup(name))
                .ok_or_else(|| Failure::new(FailureKind::NotInstalled, NOT_INSTALLED))?;
            spawn(&binary, launch)
        });
        Self::with_launcher(launcher, Relay::shared().ok())
    }

    pub fn with_launcher(launcher: Launcher, relay: Option<Arc<Relay>>) -> Self {
        Self {
            launcher,
            relay,
            helper: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("goshcoder")),
            stop_grace: Duration::from_secs(3),
            allowance: Arc::new(AllowanceSlot::default()),
            runtime_identity: Arc::new(Mutex::new(ClaudeRuntimeIdentity::default())),
        }
    }
}

impl Driver for ClaudeDriver {
    fn provider(&self) -> &'static str {
        PROVIDER_ID
    }

    fn prefix(&self) -> &'static str {
        PREFIX
    }

    fn name(&self) -> &'static str {
        NAME
    }

    fn compaction_takes_instructions(&self) -> bool {
        true
    }

    /// `--mcp-config` names a file of servers for one run.
    fn takes_mcp_servers(&self) -> bool {
        true
    }

    fn allowance(&self) -> Option<AllowanceSnapshot> {
        self.allowance.get()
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
                official_display_name: None,
                source: ModelIdentitySource::VerifiedRuntime,
                billing_detail: None,
                effective_effort: rt
                    .effort_by_requested
                    .get(&req_key)
                    .cloned()
                    .or(cfg.effective_effort),
                effort_clamped_from: None,
            };
        }
        cfg
    }

    fn open(&self, spec: &Spec) -> Result<Box<dyn Session>, Failure> {
        let cwd = std::path::absolute(&spec.cwd).unwrap_or_else(|_| spec.cwd.clone());
        let resumed = spec.resume.is_some();
        let requested_key = normalize_requested_model_key(&spec.model);
        // A session's id is GoshCoder's to choose, so it is known before
        // the program has said anything.
        let session = spec
            .resume
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let shared = Arc::new(Shared {
            session: Mutex::new(session),
            requested_key,
            cwd: cwd.clone(),
            fold: Mutex::new(Fold::default()),
            context: Mutex::new(ContextUsage::default()),
            allowance: Arc::clone(&self.allowance),
            runtime_identity: Arc::clone(&self.runtime_identity),
            known: AtomicBool::new(resumed),
            noise: Mutex::new(VecDeque::new()),
            run: AtomicU64::new(0),
        });
        // Files the run is pointed at: its instructions, and where to find
        // the helper that asks. Only the user can read them.
        let files = private_directory()?;
        let mut arguments = Vec::new();
        let mut instructions = spec.instructions.trim().to_owned();
        let mut registration = None;
        // The server a run asks its permission questions through.
        let mut helper = None;
        match spec.role {
            Role::Consult => {
                if !instructions.is_empty() {
                    instructions.push_str(agents::READ_ONLY_RULE);
                }
            }
            Role::Coding => {
                if let Some(relay) = &self.relay {
                    let key = uuid::Uuid::now_v7().to_string();
                    registration =
                        Some(relay.register(&key, Arc::clone(&shared) as Arc<dyn Asked>));
                    helper = Some(json!({
                        "command": self.helper.to_string_lossy(),
                        "args": [agents_relay::SUBCOMMAND],
                        "env": relay.environment(&key),
                    }));
                }
            }
        }
        if !instructions.is_empty() {
            let file = files.join("instructions.md");
            write_private(&file, &instructions)?;
            arguments.extend([
                "--append-system-prompt-file".to_owned(),
                file.to_string_lossy().into_owned(),
            ]);
        }
        if let Some(model) = spec.model_choice() {
            arguments.extend(["--model".to_owned(), model.to_owned()]);
        }
        let mut session = ClaudeSession {
            launcher: Arc::clone(&self.launcher),
            shared,
            cwd,
            arguments,
            asking: Vec::new(),
            helper,
            servers: Vec::new(),
            left_out: Vec::new(),
            permissions: match spec.role {
                Role::Consult => Permissions::ReadOnly,
                Role::Coding => spec.permissions,
            },
            files,
            process: None,
            stop_grace: self.stop_grace,
            _registration: registration,
        };
        if spec.role == Role::Coding {
            session.point_at_servers(&spec.mcp_servers)?;
        }
        Ok(Box::new(session))
    }
}

/// A directory of this user's for one session's files.
fn private_directory() -> Result<PathBuf, Failure> {
    let directory = std::env::temp_dir().join(format!("goshcoder-agent-{}", uuid::Uuid::now_v7()));
    let made = std::fs::create_dir_all(&directory).and_then(|()| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    });
    made.map(|()| directory.clone()).map_err(|error| {
        Failure::other(format!(
            "GoshCoder could not make {} for {NAME}: {error}",
            directory.display()
        ))
    })
}

fn write_private(path: &Path, contents: &str) -> Result<(), Failure> {
    let written = std::fs::write(path, contents).and_then(|()| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    });
    written.map_err(|error| {
        Failure::other(format!(
            "GoshCoder could not write {} for {NAME}: {error}",
            path.display()
        ))
    })
}

/// Claude Code's name for one of GoshCoder's reasoning levels.
fn effort_name(effort: &str) -> &str {
    match effort {
        // The least it has a name for.
        "minimal" => "low",
        other => other,
    }
}

struct ClaudeSession {
    launcher: Launcher,
    shared: Arc<Shared>,
    cwd: PathBuf,
    /// What every run of this session is started with.
    arguments: Vec<String>,
    /// What points a run that may act at its MCP servers: the helper that
    /// asks the user, and the user's own. A run that only reads gets none
    /// of it.
    asking: Vec<String>,
    /// The helper's entry in the file of servers.
    helper: Option<Value>,
    /// The user's MCP servers the file was written for, and the ones of
    /// them it could not hold, each with why.
    servers: Vec<agents::McpServer>,
    left_out: Vec<String>,
    /// What the next run may do without asking.
    permissions: Permissions,
    files: PathBuf,
    process: Option<Arc<Process>>,
    stop_grace: Duration,
    _registration: Option<agents_relay::Registration>,
}

impl ClaudeSession {
    /// Writes the file of MCP servers a run that may act is pointed at
    /// (`--mcp-config`): the user's own, in Claude Code's shape, and the
    /// helper that asks for permission, under the name kept for it. The
    /// file holds whatever the user put in `env` and `headers`; like every
    /// file of the session it is the user's alone to read and goes when
    /// the session does.
    fn point_at_servers(&mut self, servers: &[agents::McpServer]) -> Result<(), Failure> {
        use crate::mcp_config::Transport;
        let mut entries = Map::new();
        let mut left_out = Vec::new();
        // The helper the advisor is consulted through comes as a server of
        // that name. This session has a helper under it already, for its
        // permission questions: the one helper is told to offer both tools.
        let advised = servers
            .iter()
            .find(|server| server.name == agents_relay::SERVER);
        for server in servers {
            if server.name == agents_relay::SERVER && self.helper.is_some() {
                continue;
            }
            let entry = match &server.transport {
                // Claude Code's file has a command, its arguments and its
                // environment, and nowhere to say where it runs.
                Transport::Stdio { cwd: Some(_), .. } => {
                    left_out.push(format!(
                        "{} (it is set to run in a directory of its own, which {NAME} cannot be told)",
                        server.name
                    ));
                    continue;
                }
                Transport::Stdio {
                    command, args, env, ..
                } => json!({"command": command, "args": args, "env": env}),
                Transport::Http { url, headers } => {
                    json!({"type": "http", "url": url, "headers": headers})
                }
                Transport::Sse { url, headers } => {
                    json!({"type": "sse", "url": url, "headers": headers})
                }
            };
            entries.insert(server.name.clone(), entry);
        }
        // Last, so that nothing takes the helper's name.
        let mut extra_relay_tools: Vec<String> = Vec::new();
        if let Some(server) = advised
            && let Transport::Stdio { env, .. } = &server.transport
            && let Some(offered) = env.get(agents_relay::TOOLS_ENVIRONMENT)
        {
            for tool in offered.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if tool != agents_relay::TOOL && !extra_relay_tools.iter().any(|t| t == tool) {
                    extra_relay_tools.push(tool.to_owned());
                }
            }
        }
        if advised.is_some() && extra_relay_tools.is_empty() {
            extra_relay_tools.push(agents_relay::ADVISOR_TOOL.to_owned());
        }
        if let Some(helper) = &self.helper {
            let mut helper = helper.clone();
            if !extra_relay_tools.is_empty() {
                let mut offered = vec![agents_relay::TOOL.to_owned()];
                offered.extend(extra_relay_tools.iter().cloned());
                helper["env"][agents_relay::TOOLS_ENVIRONMENT] = json!(offered.join(","));
            }
            entries.insert(agents_relay::SERVER.to_owned(), helper);
        }
        let mut asking = Vec::new();
        if !entries.is_empty() {
            let config = self.files.join("mcp.json");
            write_private(&config, &json!({"mcpServers": entries}).to_string())?;
            asking.extend([
                "--mcp-config".to_owned(),
                config.to_string_lossy().into_owned(),
            ]);
        }
        if self.helper.is_some() {
            asking.extend([
                "--permission-prompt-tool".to_owned(),
                format!("mcp__{}__{}", agents_relay::SERVER, agents_relay::TOOL),
            ]);
        }
        // Consulting the advisor or submitting structured audit/hardening results
        // does not mutate repo files and is authorized by GoshCoder itself.
        for tool in &extra_relay_tools {
            asking.extend([
                "--allowedTools".to_owned(),
                format!("mcp__{}__{tool}", agents_relay::SERVER),
            ]);
        }
        self.asking = asking;
        self.servers = servers.to_vec();
        self.left_out = left_out;
        Ok(())
    }

    /// The running program, started (or started again, continuing the
    /// session) if there is none or the reasoning level changed.
    fn process(&mut self, effort: &str) -> Result<Arc<Process>, Failure> {
        if let Some(process) = self.process.take() {
            if process.alive.load(Ordering::Acquire) && process.effort == effort {
                self.process = Some(Arc::clone(&process));
                return Ok(process);
            }
            // The level is set when a run starts.
            process.stop(self.stop_grace);
        }
        let mut arguments = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]
        .map(str::to_owned)
        .to_vec();
        let session = lock(&self.shared.session).clone();
        let flag = if self.shared.known.load(Ordering::Acquire) {
            "--resume"
        } else {
            "--session-id"
        };
        arguments.extend([flag.to_owned(), session]);
        if !effort.is_empty() {
            arguments.extend(["--effort".to_owned(), effort.to_owned()]);
        }
        match self.permissions {
            // Only the tools that read, and nobody to ask. When the session
            // carries ONLY GoshCoder's own read-only/submission relay (during
            // an Independent Audit), keep strict built-in reading tools plus
            // `--strict-mcp-config` for the relay alone; otherwise block all MCP.
            Permissions::ReadOnly => {
                let relay_only = !self.servers.is_empty()
                    && self
                        .servers
                        .iter()
                        .all(|server| server.name == agents_relay::SERVER);
                if relay_only {
                    arguments.extend(
                        ["--tools", READING_TOOLS, "--strict-mcp-config"].map(str::to_owned),
                    );
                    arguments.extend(self.asking.iter().cloned());
                } else {
                    arguments.extend(
                        ["--tools", READING_TOOLS, "--disallowedTools", "mcp__*"]
                            .map(str::to_owned),
                    );
                }
            }
            Permissions::Ask => arguments.extend(self.asking.iter().cloned()),
            // Claude Code's own mode for running without asking. What it
            // still asks about in that mode is still put to the user.
            Permissions::Full => {
                arguments.extend(["--permission-mode", "bypassPermissions"].map(str::to_owned));
                arguments.extend(self.asking.iter().cloned());
            }
        }
        arguments.extend(self.arguments.iter().cloned());
        let started = (self.launcher)(&Launch {
            arguments,
            cwd: self.cwd.clone(),
        })?;
        let process = Arc::new(Process {
            input: Mutex::new(started.input),
            alive: AtomicBool::new(true),
            child: Mutex::new(started.child),
            interrupt: started.interrupt,
            effort: effort.to_owned(),
        });
        lock(&self.shared.noise).clear();
        let run = self.shared.run.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(errors) = started.errors {
            let shared = Arc::clone(&self.shared);
            thread::spawn(move || {
                for line in crate::agents_rpc::lossy_lines(errors) {
                    if shared.run.load(Ordering::Acquire) == run {
                        shared.note(line);
                    }
                }
            });
        }
        let shared = Arc::clone(&self.shared);
        let reading = Arc::clone(&process);
        let output = started.output;
        thread::spawn(move || {
            let current = || shared.run.load(Ordering::Acquire) == run;
            for line in crate::agents_rpc::lossy_lines(output) {
                if !current() {
                    continue;
                }
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) if value.is_object() => shared.line(&value),
                    _ if !line.trim().is_empty() => shared.note(line),
                    _ => {}
                }
            }
            reading.alive.store(false, Ordering::Release);
            // Its last words may still be on their way.
            thread::sleep(Duration::from_millis(50));
            if current() {
                shared.exited();
            }
        });
        self.process = Some(Arc::clone(&process));
        Ok(process)
    }
}

impl ClaudeSession {
    /// Sends one line to the run and starts reading the turn it begins.
    fn start(
        &mut self,
        message: &str,
        images: &[llm::ImageContent],
        effort: &str,
    ) -> Result<Running, Failure> {
        let process = self.process(effort)?;

        let (events, receiver) = mpsc::channel();
        *lock(&self.shared.fold) = Fold {
            events: Some(events),
            ..Fold::default()
        };
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": user_content(message, images)},
            "parent_tool_use_id": null,
        });
        if let Err(failure) = process.write(&line) {
            lock(&self.shared.fold).events = None;
            // It ended before it could be told anything: what it said on
            // its way out says why.
            thread::sleep(Duration::from_millis(150));
            let noise = self.shared.noise();
            return Err(if noise.trim().is_empty() {
                failure
            } else {
                failure_of(&noise)
            });
        }
        Ok(Running {
            events: receiver,
            control: Arc::new(ClaudeControl {
                process,
                shared: Arc::clone(&self.shared),
                stop_grace: self.stop_grace,
            }),
        })
    }
}

impl Session for ClaudeSession {
    fn id(&self) -> String {
        lock(&self.shared.session).clone()
    }

    fn live_context(&self) -> Option<Arc<dyn LiveContext>> {
        Some(Arc::clone(&self.shared) as Arc<dyn LiveContext>)
    }

    fn send(&mut self, message: &str, effort: &str) -> Result<Running, Failure> {
        self.start(message, &[], effort_name(effort))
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
        self.start(message, images, effort_name(effort))
    }

    /// The mode is set when a run starts, so the run is ended; the next
    /// message starts another that continues the session.
    fn set_permissions(&mut self, permissions: Permissions) -> Result<bool, Failure> {
        let servers = self.servers.clone();
        self.set_permissions_with(permissions, &servers)
    }

    /// The servers are named when a run starts too: the file is written
    /// again, and the next run is pointed at it.
    fn set_permissions_with(
        &mut self,
        permissions: Permissions,
        servers: &[agents::McpServer],
    ) -> Result<bool, Failure> {
        let mut changed = self.permissions != permissions;
        if servers != self.servers.as_slice() {
            self.point_at_servers(servers)?;
            changed = true;
        }
        if changed {
            self.permissions = permissions;
            if let Some(process) = self.process.take() {
                process.stop(self.stop_grace);
            }
        }
        Ok(true)
    }

    fn mcp_left_out(&self) -> Vec<String> {
        self.left_out.clone()
    }

    /// `/compact` is a command Claude Code runs itself, sent as a message,
    /// with what to keep after it.
    fn compact(&mut self, instructions: &str) -> Result<Option<Running>, Failure> {
        let effort = self
            .process
            .as_ref()
            .map(|process| process.effort.clone())
            .unwrap_or_default();
        // One line: the command ends where the line does.
        let instructions = instructions
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let command = if instructions.is_empty() {
            "/compact".to_owned()
        } else {
            format!("/compact {instructions}")
        };
        self.start(&command, &[], &effort).map(Some)
    }

    fn close(&mut self) {
        if let Some(process) = self.process.take() {
            process.stop(self.stop_grace);
        }
        self.shared.abandon_requests("The session was closed.");
        let _ = std::fs::remove_dir_all(&self.files);
        self.shared
            .emit(Event::Finished(Finish::failed(Failure::other(
                "The session was closed.",
            ))));
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            process.stop(self.stop_grace);
        }
        let _ = std::fs::remove_dir_all(&self.files);
    }
}

struct ClaudeControl {
    process: Arc<Process>,
    shared: Arc<Shared>,
    stop_grace: Duration,
}

impl Control for ClaudeControl {
    fn reply(&self, ask: &Ask, reply: &Reply) -> Result<(), Failure> {
        let pending = {
            let mut fold = lock(&self.shared.fold);
            fold.asked.retain(|_, id| *id != ask.id);
            fold.pending.remove(&ask.id)
        };
        // Already answered: the turn was stopped meanwhile.
        let Some(pending) = pending else {
            return Ok(());
        };
        let allow = |input: Value| {
            let mut answer = json!({"behavior": "allow"});
            // Sent back so that versions which need it keep the input;
            // left out when it is large, as the documentation asks.
            if input.is_object() && input.to_string().len() <= ECHOED_INPUT {
                answer["updatedInput"] = input;
            }
            answer
        };
        let deny = |message: &str| json!({"behavior": "deny", "message": message});
        let answer = match (&ask.kind, reply) {
            (AskKind::Approval(_), Reply::Choice { id, .. }) if id == "allow" => {
                allow(pending.input)
            }
            (AskKind::Approval(_), Reply::Choice { feedback, .. }) => {
                if feedback.trim().is_empty() {
                    deny("The user did not allow this.")
                } else {
                    deny(&format!("Not allowed: {}", feedback.trim()))
                }
            }
            (AskKind::Questions(_), Reply::Answers(answers)) => {
                // The questions as asked, with the answers by their text.
                let mut input = pending.input;
                input["answers"] = Value::Object(answers.iter().map(answer_entry).collect());
                json!({"behavior": "allow", "updatedInput": input})
            }
            (AskKind::Questions(_), _) => deny("The user did not answer."),
            (AskKind::Approval(_), _) => deny("Nobody was there to allow this."),
        };
        (pending.respond)(answer);
        Ok(())
    }

    fn interrupt(&self) -> Result<(), Failure> {
        lock(&self.shared.fold).interrupted = true;
        self.shared.abandon_requests("The user stopped the turn.");
        // The signal ends the turn and leaves the run; where it cannot be
        // sent the run is ended, and the session continues in another.
        if !(self.process.interrupt)() {
            self.process
                .stop(self.stop_grace.min(Duration::from_millis(200)));
        }
        Ok(())
    }

    fn steer(&self, _message: &str) -> Result<(), Failure> {
        Err(Failure::new(
            FailureKind::Later,
            format!("{NAME} is given a new message when its turn is over."),
        ))
    }
}

/// One question's answer as Claude Code takes it: the labels chosen, joined,
/// or what was typed.
fn answer_entry(answer: &Answer) -> (String, Value) {
    let given = if answer.selected.is_empty() {
        answer.text.clone()
    } else {
        answer.selected.join(", ")
    };
    (answer.question.clone(), json!(given))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::Receiver;

    type Say = Arc<dyn Fn(Value) + Send + Sync>;
    /// Plays one run: given each line GoshCoder writes, says lines back.
    type Play = Arc<dyn Fn(&Value, &Say) + Send + Sync>;

    /// Runs of a fake program: what each was started with and was told.
    struct Fake {
        launches: Arc<Mutex<Vec<Launch>>>,
        heard: Arc<Mutex<Vec<Value>>>,
        interrupts: Arc<Mutex<usize>>,
        launcher: Launcher,
    }

    /// `on_interrupt` is what the program says when it is interrupted;
    /// `None` is a program that cannot be signalled.
    fn fake(play: Play, on_interrupt: Option<Value>) -> Fake {
        let launches = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let interrupts = Arc::new(Mutex::new(0));
        let (launched, told, interrupted) = (
            Arc::clone(&launches),
            Arc::clone(&heard),
            Arc::clone(&interrupts),
        );
        let launcher: Launcher = Arc::new(move |launch| {
            lock(&launched).push(launch.clone());
            let (reads, says) = std::io::pipe().expect("pipe");
            let (hears, writes) = std::io::pipe().expect("pipe");
            let says = Arc::new(Mutex::new(Some(says)));
            let say: Say = {
                let says = Arc::clone(&says);
                Arc::new(move |line: Value| {
                    if let Some(says) = lock(&says).as_mut() {
                        let _ = writeln!(says, "{line}");
                    }
                })
            };
            let (play, told) = (Arc::clone(&play), Arc::clone(&told));
            let speaking = Arc::clone(&say);
            let closing = Arc::clone(&says);
            thread::spawn(move || {
                for line in BufReader::new(hears).lines().map_while(Result::ok) {
                    let line = serde_json::from_str::<Value>(&line).expect("JSON");
                    lock(&told).push(line.clone());
                    play(&line, &speaking);
                }
                // Its input closed: the program ends.
                lock(&closing).take();
            });
            let (count, answer, say) = (
                Arc::clone(&interrupted),
                on_interrupt.clone(),
                Arc::clone(&say),
            );
            Ok(Started {
                input: Box::new(writes),
                output: Box::new(reads),
                errors: None,
                child: None,
                interrupt: Box::new(move || {
                    *lock(&count) += 1;
                    match &answer {
                        Some(line) => {
                            say(line.clone());
                            true
                        }
                        None => false,
                    }
                }),
            })
        });
        Fake {
            launches,
            heard,
            interrupts,
            launcher,
        }
    }

    fn driver(fake: &Fake, relay: Option<Arc<Relay>>) -> ClaudeDriver {
        let mut driver = ClaudeDriver::with_launcher(Arc::clone(&fake.launcher), relay);
        driver.stop_grace = Duration::from_millis(100);
        driver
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

    fn result(subtype: &str, words: &str, is_error: bool) -> Value {
        // The model that did the work, and a smaller one that helped.
        json!({"type": "result", "subtype": subtype, "is_error": is_error, "result": words,
               "session_id": "sess-1", "num_turns": 1, "total_cost_usd": 0.0,
               "usage": {"input_tokens": 9, "output_tokens": 9},
               "modelUsage": {
                   "claude-helper": {"outputTokens": 3, "contextWindow": 200_000},
                   "claude-main": {"outputTokens": 40, "contextWindow": 1_000_000}}})
    }

    fn delta(kind: &str, field: &str, words: &str) -> Value {
        json!({"type": "stream_event", "session_id": "sess-1", "parent_tool_use_id": null,
               "event": {"type": "content_block_delta", "index": 0,
                         "delta": {"type": kind, field: words}}})
    }

    fn message_start(id: &str) -> Value {
        json!({"type": "stream_event", "session_id": "sess-1", "parent_tool_use_id": null,
               "event": {"type": "message_start", "message": {"id": id, "role": "assistant"}}})
    }

    fn assistant(id: &str, block: Value) -> Value {
        json!({"type": "assistant", "session_id": "sess-1", "parent_tool_use_id": null,
               "message": {"id": id, "role": "assistant", "content": [block],
                           "usage": {"input_tokens": 100, "output_tokens": 20,
                                     "cache_read_input_tokens": 600, "cache_creation_input_tokens": 30}}})
    }

    fn flag<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
        launch
            .arguments
            .iter()
            .position(|argument| argument == name)
            .and_then(|at| launch.arguments.get(at + 1))
            .map(String::as_str)
    }

    #[test]
    fn a_turn_is_a_line_of_json_in_and_events_out() {
        let fake = fake(
            Arc::new(|_, say| {
                say(
                    json!({"type": "system", "subtype": "init", "session_id": "sess-1",
                           "model": "claude-sonnet-5", "tools": ["Bash"], "mcp_servers": []}),
                );
                say(message_start("msg_1"));
                say(delta("thinking_delta", "thinking", "Tests first."));
                say(assistant(
                    "msg_1",
                    json!({"type": "thinking", "thinking": "Tests first."}),
                ));
                say(delta("text_delta", "text", "Running "));
                say(delta("text_delta", "text", "the tests."));
                say(assistant(
                    "msg_1",
                    json!({"type": "text", "text": "Running the tests."}),
                ));
                say(assistant(
                    "msg_1",
                    json!({"type": "tool_use", "id": "toolu_1", "name": "Bash",
                    "input": {"command": "cargo test", "description": "Run the tests"}}),
                ));
                // A subagent's own steps are not this conversation's.
                say(json!({"type": "assistant", "parent_tool_use_id": "toolu_1",
                    "message": {"id": "msg_sub", "content": [{"type": "text", "text": "inside"}]}}));
                say(
                    json!({"type": "user", "session_id": "sess-1", "parent_tool_use_id": null,
                    "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
                        "content": [{"type": "text", "text": "3 passed"}], "is_error": false}]}}),
                );
                say(message_start("msg_2"));
                say(delta("text_delta", "text", "All pass."));
                say(assistant(
                    "msg_2",
                    json!({"type": "text", "text": "All pass."}),
                ));
                say(result("success", "All pass.", false));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let chosen = session.id();
        assert!(uuid::Uuid::parse_str(&chosen).is_ok(), "a valid UUID");
        let running = session.send("run the tests", "minimal").expect("a turn");
        let events = collect(&running.events);

        let launch = lock(&fake.launches)[0].clone();
        assert_eq!(
            launch.arguments[..7],
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages"
            ]
        );
        assert_eq!(flag(&launch, "--session-id"), Some(chosen.as_str()));
        assert_eq!(flag(&launch, "--effort"), Some("low"));
        assert_eq!(flag(&launch, "--model"), None, "its own default");
        assert!(launch.cwd.is_absolute());
        assert_eq!(
            lock(&fake.heard)[0],
            json!({"type": "user", "message": {"role": "user", "content": "run the tests"},
                   "parent_tool_use_id": null})
        );

        let texts = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        // Streamed once, not again when the whole block arrives.
        assert_eq!(texts, "Running the tests.\n\nAll pass.");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Thinking(_)))
                .count(),
            1
        );
        let start = events
            .iter()
            .find_map(|event| match event {
                Event::ToolStarted(start) => Some(start.clone()),
                _ => None,
            })
            .expect("a tool call");
        assert_eq!(start.name, "Bash");
        assert_eq!(start.label, "Run the tests");
        assert_eq!(
            start.activity,
            Activity::Shell {
                command: "cargo test".to_owned()
            }
        );
        assert!(events.contains(&Event::ToolFinished(ToolEnd {
            id: "toolu_1".to_owned(),
            output: "3 passed".to_owned(),
            is_error: false,
            diff: String::new(),
            background: false,
        })));
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Completed);
        // The last response's counts, not the turn's sum.
        assert_eq!(
            (
                finish.usage.input,
                finish.usage.cache_read,
                finish.usage.output
            ),
            (100, 600, 20)
        );
        // How large the context of the model that did the work is.
        assert!(events.contains(&Event::Window(1_000_000)), "{events:?}");
        assert!(!events.contains(&Event::Window(200_000)));
        // The session's id is the one Claude Code reports.
        assert_eq!(session.id(), "sess-1");

        // The next message goes to the same run.
        collect(&session.send("and again", "minimal").expect("a turn").events);
        assert_eq!(lock(&fake.launches).len(), 1);
        // A different level needs a new run, which continues the session.
        collect(&session.send("think harder", "high").expect("a turn").events);
        let launches = lock(&fake.launches);
        assert_eq!(launches.len(), 2);
        assert_eq!(flag(&launches[1], "--resume"), Some("sess-1"));
        assert_eq!(flag(&launches[1], "--effort"), Some("high"));
    }

    #[test]
    fn text_that_was_not_streamed_is_still_said_once() {
        let fake = fake(
            Arc::new(|_, say| {
                // No deltas at all.
                say(assistant(
                    "msg_1",
                    json!({"type": "text", "text": "Hello."}),
                ));
                // Deltas that carried only the beginning.
                say(message_start("msg_2"));
                say(delta("text_delta", "text", "Half"));
                say(assistant(
                    "msg_2",
                    json!({"type": "text", "text": "Half and whole."}),
                ));
                say(result("success", "", false));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let events = collect(&session.send("hi", "").expect("a turn").events);
        let texts = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(texts, "Hello.\n\nHalf and whole.");
        assert_eq!(flag(&lock(&fake.launches)[0], "--effort"), None);
    }

    #[test]
    fn permission_is_asked_through_the_helper_and_answered_as_claude_code_reads_it() {
        let relay = Relay::start().expect("a relay");
        let fake = fake(Arc::new(|_, _| {}), None);
        let driver = driver(&fake, Some(Arc::clone(&relay)));
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("edit it", "").expect("a turn");

        // The run is pointed at the helper by a file only the user reads.
        let launch = lock(&fake.launches)[0].clone();
        assert_eq!(
            flag(&launch, "--permission-prompt-tool"),
            Some("mcp__goshcoder__approve")
        );
        let config = PathBuf::from(flag(&launch, "--mcp-config").expect("a configuration"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&config)
                .expect("the file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "nobody else reads the token");
        }
        let servers: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).expect("the file"))
                .expect("JSON");
        let helper = &servers["mcpServers"]["goshcoder"];
        assert_eq!(helper["args"], json!(["agent-relay"]));
        let environment = helper["env"].as_object().expect("an environment");
        // The token is in the file, not among the program's arguments.
        let token = environment[agents_relay::TOKEN_ENVIRONMENT]
            .as_str()
            .expect("a token");
        assert!(
            !launch
                .arguments
                .iter()
                .any(|argument| argument.contains(token))
        );

        // What the helper would pass on, sent straight to the relay.
        let ask_through_helper = |request: Value| {
            let mut helper = std::net::TcpStream::connect(
                environment[agents_relay::ADDRESS_ENVIRONMENT]
                    .as_str()
                    .expect("an address"),
            )
            .expect("the relay");
            writeln!(
                helper,
                "{}",
                json!({"hello": {"token": token,
                                 "session": environment[agents_relay::SESSION_ENVIRONMENT]}})
            )
            .expect("said");
            writeln!(helper, "{}", json!({"ask": {"id": 1, "request": request}})).expect("asked");
            helper
        };
        let answer_from = |helper: std::net::TcpStream| {
            let mut line = String::new();
            BufReader::new(helper)
                .read_line(&mut line)
                .expect("an answer");
            serde_json::from_str::<Value>(&line).expect("JSON")["answer"].clone()
        };

        let edit = json!({"file_path": std::env::temp_dir().join("a.rs"), "old_string": "one\ntwo", "new_string": "one\n2"});
        let helper = ask_through_helper(
            json!({"tool_name": "Edit", "input": edit, "tool_use_id": "toolu_7"}),
        );
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Change this file?");
        assert!(ask.detail.starts_with("a.rs\n\n"), "{}", ask.detail);
        assert!(ask.detail.contains("-two\n+2"));
        assert_eq!(ask.tool.as_deref(), Some("toolu_7"));
        running
            .control
            .reply(
                &ask,
                &Reply::Choice {
                    id: "allow".to_owned(),
                    feedback: String::new(),
                },
            )
            .expect("answered");
        // Allowed, with the input it asked about.
        assert_eq!(
            answer_from(helper),
            json!({"id": 1, "behavior": "allow", "updatedInput": edit})
        );

        // A refusal carries what the user said.
        let helper =
            ask_through_helper(json!({"tool_name": "Bash", "input": {"command": "rm -rf build"}}));
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(
            (ask.title.as_str(), ask.detail.as_str()),
            ("Run this command?", "rm -rf build")
        );
        let AskKind::Approval(choices) = &ask.kind else {
            panic!("not an approval");
        };
        assert!(
            choices
                .iter()
                .any(|choice| !choice.allows && choice.takes_feedback)
        );
        running
            .control
            .reply(
                &ask,
                &Reply::Choice {
                    id: "deny".to_owned(),
                    feedback: "use cargo clean".to_owned(),
                },
            )
            .expect("answered");
        assert_eq!(
            answer_from(helper),
            json!({"id": 1, "behavior": "deny",
                   "message": "Not allowed: use cargo clean"})
        );

        // A question is answered with the questions and the answers.
        let questions = json!([{"question": "Tabs or spaces?", "header": "Style", "multiSelect": false,
                                "options": [{"label": "tabs", "description": "as it is"}, {"label": "spaces", "description": ""}]}]);
        let helper = ask_through_helper(
            json!({"tool_name": "AskUserQuestion", "input": {"questions": questions}}),
        );
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        let AskKind::Questions(asked) = &ask.kind else {
            panic!("not a question");
        };
        assert_eq!(asked[0].header, "Style");
        assert_eq!(asked[0].options.len(), 2);
        running
            .control
            .reply(
                &ask,
                &Reply::Answers(vec![Answer {
                    question: "Tabs or spaces?".to_owned(),
                    selected: vec!["spaces".to_owned()],
                    text: String::new(),
                }]),
            )
            .expect("answered");
        assert_eq!(
            answer_from(helper),
            json!({"id": 1, "behavior": "allow",
                   "updatedInput": {"questions": questions, "answers": {"Tabs or spaces?": "spaces"}}})
        );

        // A request that is not in the SDK's words is still put to the user.
        let helper = ask_through_helper(json!({"something": "else"}));
        let Event::Asked(ask) = next(&running.events, |event| matches!(event, Event::Asked(_)))
        else {
            unreachable!()
        };
        assert_eq!(ask.title, "Allow this?");
        assert!(ask.detail.contains("\"something\": \"else\""));
        // Closing the session refuses what is open and removes its files.
        session.close();
        assert_eq!(answer_from(helper)["behavior"], "deny");
        assert!(!config.exists());
    }

    /// The user's MCP servers go in the file a run that may act is pointed
    /// at, in Claude Code's own shape and beside the helper that asks; a
    /// run that only reads is pointed at no file at all.
    #[test]
    fn the_users_mcp_servers_are_in_the_file_a_run_that_may_act_is_pointed_at() {
        use crate::mcp_config::Transport;
        let server = |name: &str, transport| agents::McpServer {
            name: name.to_owned(),
            transport,
            start_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_secs(120),
        };
        let pairs = |name: &str, value: &str| {
            std::collections::BTreeMap::from([(name.to_owned(), value.to_owned())])
        };
        let users = vec![
            server(
                "files",
                Transport::Stdio {
                    command: "npx".to_owned(),
                    args: vec!["-y".to_owned(), "files-server".to_owned()],
                    env: pairs("API_KEY", "s3cret"),
                    cwd: None,
                },
            ),
            server(
                "rooted",
                Transport::Stdio {
                    command: "rooted".to_owned(),
                    args: Vec::new(),
                    env: std::collections::BTreeMap::new(),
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
                    headers: std::collections::BTreeMap::new(),
                },
            ),
        ];
        let relay = Relay::start().expect("a relay");
        let fake = fake(Arc::new(|_, say| say(result("success", "", false))), None);
        let driver = driver(&fake, Some(relay));
        assert!(Driver::takes_mcp_servers(&driver));
        let mut session = driver
            .open(&Spec {
                mcp_servers: users.clone(),
                ..spec(Role::Coding)
            })
            .expect("a session");
        collect(&session.send("go", "").expect("a turn").events);
        let launch = |index: usize| lock(&fake.launches)[index].clone();
        let servers_of = |launch: &Launch| -> Value {
            let config = flag(launch, "--mcp-config").expect("a file of servers");
            serde_json::from_str(&std::fs::read_to_string(config).expect("the file")).expect("JSON")
        };
        let written = servers_of(&launch(0));
        let servers = written["mcpServers"].as_object().expect("servers");
        assert_eq!(
            servers.keys().collect::<Vec<_>>(),
            ["events", "files", "goshcoder", "search"]
        );
        assert_eq!(
            servers["files"],
            json!({"command": "npx", "args": ["-y", "files-server"], "env": {"API_KEY": "s3cret"}})
        );
        assert_eq!(
            servers["search"],
            json!({"type": "http", "url": "https://mcp.example.com/mcp",
                   "headers": {"Authorization": "Bearer s3cret"}})
        );
        assert_eq!(
            servers["events"],
            json!({"type": "sse", "url": "https://mcp.example.com/sse", "headers": {}})
        );
        // The helper is still the one that is asked for permission.
        assert_eq!(servers["goshcoder"]["args"], json!(["agent-relay"]));
        assert_eq!(
            flag(&launch(0), "--permission-prompt-tool"),
            Some("mcp__goshcoder__approve")
        );
        // What Claude Code's file has no place for is named, not dropped
        // in silence.
        assert_eq!(
            session.mcp_left_out(),
            [
                "rooted (it is set to run in a directory of its own, which Claude Code cannot be told)"
            ]
        );
        // The values are in the file, which only the user reads, and not
        // among the program's arguments.
        assert!(
            !launch(0)
                .arguments
                .iter()
                .any(|argument| argument.contains("s3cret"))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let config = flag(&launch(0), "--mcp-config").expect("a file").to_owned();
            let mode = std::fs::metadata(config)
                .expect("the file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "nobody else reads the file");
        }

        // A plan is made: the next run only reads, with no file of servers
        // and every MCP tool refused.
        assert!(
            session
                .set_permissions_with(Permissions::ReadOnly, &[])
                .expect("an answer")
        );
        collect(&session.send("plan", "").expect("a turn").events);
        assert_eq!(flag(&launch(1), "--mcp-config"), None);
        assert_eq!(flag(&launch(1), "--disallowedTools"), Some("mcp__*"));
        assert!(session.mcp_left_out().is_empty());

        // The plan is carried out: the servers are back, as they are set
        // up by then.
        assert!(
            session
                .set_permissions_with(Permissions::Ask, &users[..1])
                .expect("an answer")
        );
        collect(&session.send("build", "").expect("a turn").events);
        let written = servers_of(&launch(2));
        assert_eq!(
            written["mcpServers"]
                .as_object()
                .expect("servers")
                .keys()
                .collect::<Vec<_>>(),
            ["files", "goshcoder"]
        );
        // Nothing changed: the run goes on.
        assert!(
            session
                .set_permissions_with(Permissions::Ask, &users[..1])
                .expect("an answer")
        );
        collect(&session.send("more", "").expect("a turn").events);
        assert_eq!(lock(&fake.launches).len(), 3);
        session.close();

        // A consultation is pointed at nothing, whatever it is opened with,
        // and without the helper a file is written for the servers alone.
        let consulted = fake_consultation(&driver, &fake, &users);
        assert_eq!(flag(&consulted, "--mcp-config"), None);
        let bare = ClaudeDriver::with_launcher(Arc::clone(&fake.launcher), None);
        let mut session = bare
            .open(&Spec {
                mcp_servers: users[..1].to_vec(),
                ..spec(Role::Coding)
            })
            .expect("a session");
        collect(&session.send("go", "").expect("a turn").events);
        let last = lock(&fake.launches).last().cloned().expect("a run");
        assert_eq!(flag(&last, "--permission-prompt-tool"), None);
        assert_eq!(
            servers_of(&last)["mcpServers"]
                .as_object()
                .expect("servers")
                .keys()
                .collect::<Vec<_>>(),
            ["files"]
        );
        session.close();
    }

    /// Opens a consultation with `servers` (which the bridge never does)
    /// and returns what its run was started with.
    fn fake_consultation(
        driver: &ClaudeDriver,
        fake: &Fake,
        servers: &[agents::McpServer],
    ) -> Launch {
        let mut session = driver
            .open(&Spec {
                mcp_servers: servers.to_vec(),
                ..spec(Role::Consult)
            })
            .expect("a session");
        collect(&session.send("advise", "").expect("a turn").events);
        session.close();
        lock(&fake.launches).last().cloned().expect("a run")
    }

    #[test]
    fn what_a_run_may_do_without_asking_is_claude_codes_own_mode_for_it() {
        let relay = Relay::start().expect("a relay");
        let fake = fake(
            Arc::new(|line, say| {
                let said = line["message"]["content"].as_str().unwrap_or_default();
                if said == "/compact" || said.starts_with("/compact ") {
                    say(
                        json!({"type": "system", "subtype": "compact_boundary", "session_id": "sess-1",
                               "compact_metadata": {"trigger": "manual", "pre_tokens": 150_000}}),
                    );
                }
                say(result("success", "", false));
            }),
            None,
        );
        let driver = driver(&fake, Some(relay));
        let mut session = driver
            .open(&Spec {
                permissions: Permissions::Full,
                ..spec(Role::Coding)
            })
            .expect("a session");
        collect(&session.send("go", "").expect("a turn").events);
        let launch = |index: usize| lock(&fake.launches)[index].clone();
        assert_eq!(
            flag(&launch(0), "--permission-mode"),
            Some("bypassPermissions")
        );
        // What it still asks about in that mode still reaches the user.
        assert_eq!(
            flag(&launch(0), "--permission-prompt-tool"),
            Some("mcp__goshcoder__approve")
        );

        // Asking again: another run, which continues the session and is
        // started as Claude Code is configured.
        assert!(
            session
                .set_permissions(Permissions::Ask)
                .expect("an answer")
        );
        collect(&session.send("again", "").expect("a turn").events);
        assert_eq!(flag(&launch(1), "--permission-mode"), None);
        assert_eq!(flag(&launch(1), "--resume"), Some("sess-1"));
        assert!(flag(&launch(1), "--permission-prompt-tool").is_some());

        // Planning: the tools that read, and nobody to ask.
        assert!(
            session
                .set_permissions(Permissions::ReadOnly)
                .expect("an answer")
        );
        collect(&session.send("plan", "").expect("a turn").events);
        assert_eq!(flag(&launch(2), "--tools"), Some("Read,Glob,Grep"));
        assert_eq!(flag(&launch(2), "--permission-prompt-tool"), None);
        assert_eq!(flag(&launch(2), "--resume"), Some("sess-1"));
        // The same level again changes nothing and starts nothing.
        assert!(
            session
                .set_permissions(Permissions::ReadOnly)
                .expect("an answer")
        );
        collect(&session.send("more", "").expect("a turn").events);
        assert_eq!(lock(&fake.launches).len(), 3);

        // Compaction is Claude Code's own command, sent as a message.
        let running = session.compact("").expect("asked").expect("it can");
        let events = collect(&running.events);
        assert_eq!(
            lock(&fake.heard).last().expect("a line")["message"]["content"],
            "/compact"
        );
        assert!(events.contains(&Event::Notice(
            "Claude Code compacted its context, which held 150000 tokens.".to_owned()
        )));
        // What to keep goes after the command, on its line.
        let running = session
            .compact("keep the\ntest names")
            .expect("asked")
            .expect("it can");
        collect(&running.events);
        assert_eq!(
            lock(&fake.heard).last().expect("a line")["message"]["content"],
            "/compact keep the test names"
        );
    }

    /// Claude Code's input takes the Messages API's content blocks: a
    /// picture is an `image` block with its base64, before the words.
    #[test]
    fn pictures_go_as_image_blocks_before_the_words() {
        let picture = llm::ImageContent {
            data: "AAAA".to_owned(),
            mime_type: "image/jpeg".to_owned(),
        };
        let block = json!({"type": "image",
            "source": {"type": "base64", "media_type": "image/jpeg", "data": "AAAA"}});
        assert_eq!(user_content("hello", &[]), json!("hello"));
        assert_eq!(
            user_content("what is this?", std::slice::from_ref(&picture)),
            json!([block, {"type": "text", "text": "what is this?"}])
        );
        assert_eq!(user_content("", &[picture]), json!([block]));
    }

    #[test]
    fn a_run_that_was_replaced_does_not_end_the_turn_of_the_one_that_replaced_it() {
        // The second run answers only after the first has had time to go.
        let fake = fake(
            Arc::new(|line, say| {
                if line["message"]["content"] == "second" {
                    thread::sleep(Duration::from_millis(250));
                }
                say(result("success", "", false));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        collect(&session.send("first", "low").expect("a turn").events);
        // Another level of reasoning: the first run is told to leave, and
        // leaves while the second is at work.
        let events = collect(&session.send("second", "high").expect("a turn").events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Completed, "{events:?}");
        assert_eq!(lock(&fake.launches).len(), 2);
    }

    #[test]
    fn a_consultation_can_only_read_and_asks_nobody() {
        let relay = Relay::start().expect("a relay");
        let fake = fake(Arc::new(|_, say| say(result("success", "", false))), None);
        let driver = driver(&fake, Some(relay));
        let mut consult = spec(Role::Consult);
        consult.model = "opus".to_owned();
        consult.instructions = "You review plans.".to_owned();
        let mut session = driver.open(&consult).expect("a session");
        collect(
            &session
                .send("is this sound?", "xhigh")
                .expect("a turn")
                .events,
        );
        let launch = lock(&fake.launches)[0].clone();
        assert_eq!(flag(&launch, "--tools"), Some("Read,Glob,Grep"));
        assert_eq!(flag(&launch, "--disallowedTools"), Some("mcp__*"));
        assert_eq!(flag(&launch, "--permission-prompt-tool"), None);
        assert_eq!(flag(&launch, "--mcp-config"), None);
        assert_eq!(flag(&launch, "--model"), Some("opus"));
        assert_eq!(flag(&launch, "--effort"), Some("xhigh"));
        // Its role is the system prompt's, not the message's.
        let file = flag(&launch, "--append-system-prompt-file").expect("instructions");
        let standing = std::fs::read_to_string(file).expect("the file");
        assert!(
            standing.starts_with("You review plans.") && standing.contains("only read and answer")
        );
        assert_eq!(lock(&fake.heard)[0]["message"]["content"], "is this sound?");
        drop(session);
        assert!(!Path::new(file).exists());
    }

    #[test]
    fn stopping_a_turn_interrupts_the_run_or_ends_it_and_the_session_goes_on() {
        // A run that takes the signal ends its turn and stays.
        let staying = fake(
            Arc::new(|line, say| {
                if line["message"]["content"] == "after" {
                    say(result("success", "", false));
                }
            }),
            Some(result("error_during_execution", "", true)),
        );
        let driver = driver(&staying, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("long", "").expect("a turn");
        running.control.interrupt().expect("interrupted");
        let events = collect(&running.events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Cancelled);
        assert_eq!(*lock(&staying.interrupts), 1);
        collect(&session.send("after", "").expect("a turn").events);
        assert_eq!(lock(&staying.launches).len(), 1, "the same run");
        // A message while a turn runs waits for the turn to be over.
        let failure = running.control.steer("also this").expect_err("later");
        assert_eq!(failure.kind, FailureKind::Later);

        // One that cannot be signalled is ended; the next message continues
        // the session in another run.
        let ending = fake(
            Arc::new(|line, say| {
                if line["message"]["content"] == "first" {
                    say(json!({"type": "system", "subtype": "init", "session_id": "sess-9"}));
                } else {
                    say(result("success", "", false));
                }
            }),
            None,
        );
        let driver = self::driver(&ending, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("a session");
        let running = session.send("first", "").expect("a turn");
        // It has said which session it is before it is stopped.
        for _ in 0..400 {
            if session.id() == "sess-9" {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        running.control.interrupt().expect("interrupted");
        let events = collect(&running.events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        assert_eq!(finish.outcome, Outcome::Cancelled);
        collect(&session.send("second", "").expect("a turn").events);
        let launches = lock(&ending.launches);
        assert_eq!(launches.len(), 2);
        assert_eq!(flag(&launches[1], "--resume"), Some("sess-9"));
    }

    #[test]
    fn failures_are_read_from_what_claude_code_says() {
        let outcome = |line: Value| {
            let fake = fake(Arc::new(move |_, say| say(line.clone())), None);
            let driver = driver(&fake, None);
            let mut session = driver.open(&spec(Role::Coding)).expect("a session");
            let events = collect(&session.send("hello", "").expect("a turn").events);
            let Some(Event::Finished(finish)) = events.last() else {
                panic!("no end");
            };
            finish.outcome.clone()
        };
        let Outcome::Failed(failure) =
            outcome(result("success", "Not logged in · Please run /login", true))
        else {
            panic!("not a failure");
        };
        assert_eq!(failure.kind, FailureKind::SignedOut);
        assert!(failure.message.contains("Run `claude`"));

        let Outcome::Failed(failure) = outcome(result(
            "error_during_execution",
            "You've hit your session limit · resets 3:45pm",
            true,
        )) else {
            panic!("not a failure");
        };
        assert_eq!(failure.kind, FailureKind::Quota);
        assert!(
            failure
                .message
                .contains("does not switch to another account")
        );
        assert!(failure.message.contains("resets 3:45pm"));

        // Out of steps is an end, with a word about it.
        assert_eq!(
            outcome(result("error_max_turns", "", true)),
            Outcome::Completed
        );

        // A session it no longer has, said in plain text as it exits.
        let gone = fake(
            Arc::new(|_, say| {
                say(json!("No conversation found with session ID: 0190-gone"));
            }),
            None,
        );
        // The fake says a JSON string, which is not an event: noise.
        let driver = driver(&gone, None);
        let mut earlier = spec(Role::Coding);
        earlier.resume = Some("0190-gone".to_owned());
        let mut session = driver.open(&earlier).expect("a session");
        let running = session.send("hello", "").expect("a turn");
        assert_eq!(
            flag(&lock(&gone.launches)[0], "--resume"),
            Some("0190-gone")
        );
        // The program exits after saying so.
        drop(session);
        let events = collect(&running.events);
        let Some(Event::Finished(finish)) = events.last() else {
            panic!("no end");
        };
        let Outcome::Failed(failure) = &finish.outcome else {
            panic!("not a failure: {:?}", finish.outcome);
        };
        assert_eq!(failure.kind, FailureKind::NoSession);
    }

    #[test]
    fn tools_are_read_by_their_names_and_the_program_is_found() {
        let read = |tool: &str, input: Value| activity_of(tool, &input);
        assert_eq!(
            read("Write", json!({"file_path": "/w/a.rs", "content": "x"})),
            Activity::Write {
                path: "/w/a.rs".to_owned()
            }
        );
        assert_eq!(
            read("Grep", json!({"pattern": "TODO"})),
            Activity::Search {
                pattern: "TODO".to_owned()
            }
        );
        assert_eq!(
            read("WebFetch", json!({"url": "https://example.com"})),
            Activity::Other
        );
        assert_eq!(
            read("mcp__files__write_file", json!({"path": "/w/b.rs"})),
            Activity::Write {
                path: "/w/b.rs".to_owned()
            }
        );
        // An edit's change is kept for its card.
        let start = tool_start(
            "t",
            &json!({"name": "Edit", "input": {"file_path": "a", "old_string": "x\ny", "new_string": "x\nz"}}),
        );
        assert_eq!(change_of(&start), "@@ -2,1 +2,1 @@\n-y\n+z");

        let said = |name: &str| (name == BINARY_ENVIRONMENT).then(|| "/opt/claude".to_owned());
        assert_eq!(find_binary(said), Some(PathBuf::from("/opt/claude")));
        let nowhere = |name: &str| (name == "PATH").then(|| "/nonexistent".to_owned());
        assert_eq!(find_binary(nowhere), None);
        assert!(!agents::installed(PROVIDER_ID, &nowhere));
        assert_eq!(effort_name("minimal"), "low");
        assert_eq!(effort_name("max"), "max");
    }

    #[test]
    fn claude_compact_boundary_marks_context_unknown_after_compaction() {
        let fake = fake(
            Arc::new(|_, say| {
                say(json!({"type": "system", "subtype": "init", "session_id": "s-compact"}));
                say(json!({
                    "type": "system",
                    "subtype": "compact_boundary",
                    "session_id": "s-compact",
                    "compact_metadata": {"trigger": "auto", "pre_tokens": 180_000}
                }));
                say(json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "session_id": "s-compact",
                    "modelUsage": {"claude-opus-4-6": {"inputTokens": 0, "outputTokens": 0, "contextWindow": 200_000}}
                }));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let running = session.send("continue", "").expect("turn");
        let events = collect(&running.events);
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Context(usage) if usage.occupancy == agents::ContextOccupancy::UnknownAfterCompaction
            )),
            "Claude compact_boundary must emit UnknownAfterCompaction: {events:?}"
        );
    }

    #[test]
    fn claude_captures_rate_limit_event_separates_session_tokens_and_never_polls() {
        let now_secs = agents::now_epoch_ms() / 1_000;
        let fake = fake(
            Arc::new(move |_, say| {
                say(json!({"type": "system", "subtype": "init", "session_id": "s-rl"}));
                say(json!({
                    "type": "rate_limit_event",
                    "rate_limit_info": {
                        "status": "allowed_warning",
                        "resetsAt": now_secs + 3600,
                        "rateLimitType": "five_hour",
                        "utilization": 0.52
                    }
                }));
                say(json!({
                    "type": "assistant",
                    "message": {
                        "content": [{"type": "text", "text": "Reviewed."}],
                        "usage": {"input_tokens": 24_000, "cache_read_input_tokens": 10_000, "output_tokens": 400}
                    }
                }));
                say(json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "session_id": "s-rl",
                    "total_cost_usd": 0.0,
                    "modelUsage": {
                        "claude-opus-4-6": {
                            "inputTokens": 240_000,
                            "outputTokens": 12_000,
                            "cacheReadInputTokens": 80_000,
                            "contextWindow": 200_000
                        }
                    }
                }));
            }),
            None,
        );
        let driver = driver(&fake, None);
        assert!(
            !driver.supports_allowance_refresh(),
            "Claude Code -p must never spawn turns solely to poll allowance"
        );
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let events = collect(&session.send("review", "").expect("turn").events);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Context(ctx) if ctx.occupancy == agents::ContextOccupancy::Measured(34_000)
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::SessionTokens(t) if t.input == 240_000 && t.output == 12_000 && t.cache_read == 80_000
        )));
        let snap = driver.allowance().expect("claude rate limit snapshot");
        assert_eq!(snap.kind, agents::AllowanceKind::Reported);
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].label, "5h");
        assert!((snap.windows[0].remaining_percent.unwrap() - 48.0).abs() < 0.01);
        driver.clear_allowance();
        assert!(driver.allowance().is_none());
    }

    #[test]
    fn claude_incremental_rate_limit_events_merge_windows_and_model_pools() {
        let now_secs = (agents::now_epoch_ms() / 1_000) + 3_600 * 5;
        let weekly_secs = (agents::now_epoch_ms() / 1_000) + 86_400 * 5 + 3_600 * 9;
        let ev_5h = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "five_hour",
                "utilization": 0.36,
                "resetsAt": now_secs,
                "planType": "max"
            }
        });
        let ev_7d = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "seven_day",
                "utilization": 0.58,
                "resetsAt": weekly_secs,
                "planType": "max"
            }
        });
        let ev_opus = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed_warning",
                "rateLimitType": "seven_day_opus",
                "utilization": 0.85,
                "resetsAt": weekly_secs,
                "planType": "max"
            }
        });
        let now_ms = agents::now_epoch_ms();
        let (s1, rep1) = parse_claude_rate_limit_event(&ev_5h, now_ms).expect("5h");
        let (s2, rep2) = parse_claude_rate_limit_event(&ev_7d, now_ms).expect("7d");
        let (s3, rep3) = parse_claude_rate_limit_event(&ev_opus, now_ms).expect("7d opus");
        assert!(!rep1 && !rep2 && !rep3);

        let mut merged_slot = Some(s1);
        merge_claude_allowance(&mut merged_slot, s2);
        merge_claude_allowance(&mut merged_slot, s3);
        let merged = merged_slot.expect("merged");
        assert_eq!(merged.windows.len(), 3);
        assert_eq!(merged.windows[0].label, "5h");
        assert_eq!(merged.windows[0].pool, None);
        assert!((merged.windows[0].remaining_percent.unwrap() - 64.0).abs() < 0.01);
        assert_eq!(merged.windows[1].label, "7d");
        assert_eq!(merged.windows[1].pool, None);
        assert!((merged.windows[1].remaining_percent.unwrap() - 42.0).abs() < 0.01);
        assert_eq!(merged.windows[1].resets_at_ms, Some(weekly_secs * 1_000));
        assert_eq!(merged.windows[2].label, "7d");
        assert_eq!(merged.windows[2].pool.as_deref(), Some("Opus"));
        assert!((merged.windows[2].remaining_percent.unwrap() - 15.0).abs() < 0.01);
    }

    #[test]
    fn claude_driver_verifies_alias_identity_from_runtime_metadata_and_tracks_switches() {
        let rev_before = agents::model_identity_revision();
        let fake = fake(
            Arc::new(|heard, say| {
                let prompt = heard
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let (resolved, effort) = if prompt.contains("sonnet") {
                    ("claude-sonnet-4-6-20260701", "high")
                } else {
                    ("claude-opus-5-5-20260915", "xhigh")
                };
                say(json!({
                    "type": "system",
                    "subtype": "init",
                    "session_id": "sess-ident",
                    "model": resolved,
                    "effortLevel": effort,
                    "tools": [],
                    "mcp_servers": []
                }));
                say(json!({
                    "type": "assistant",
                    "session_id": "sess-ident",
                    "parent_tool_use_id": null,
                    "message": {
                        "id": "m1",
                        "role": "assistant",
                        "model": resolved,
                        "content": [{"type": "text", "text": "Verified."}]
                    }
                }));
                say(json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "session_id": "sess-ident",
                    "total_cost_usd": 0.0,
                    "modelUsage": {
                        resolved: {"inputTokens": 100, "outputTokens": 20, "contextWindow": 200_000}
                    }
                }));
            }),
            None,
        );
        let driver = driver(&fake, None);

        // Before running, alias `opus` is never guessed as 5.5 unless configured.
        let mut opus_spec = spec(Role::Consult);
        opus_spec.model = "opus".to_owned();
        let mut opus_session = driver.open(&opus_spec).expect("open opus");
        let _ = collect(
            &opus_session
                .send("advise opus", "xhigh")
                .expect("turn")
                .events,
        );

        let opus_id = driver.resolve_model_identity("opus", None);
        assert_eq!(opus_id.source, agents::ModelIdentitySource::VerifiedRuntime);
        assert_eq!(
            opus_id.resolved_id.as_deref(),
            Some("claude-opus-5-5-20260915")
        );
        assert_eq!(opus_id.display_model_name(), "Opus 5.5");
        assert_eq!(opus_id.effective_effort.as_deref(), Some("xhigh"));
        assert!(agents::model_identity_revision() > rev_before);

        // Switching to `sonnet` tracks its resolved runtime identity independently.
        let mut sonnet_spec = spec(Role::Consult);
        sonnet_spec.model = "sonnet".to_owned();
        let mut sonnet_session = driver.open(&sonnet_spec).expect("open sonnet");
        let _ = collect(
            &sonnet_session
                .send("check sonnet", "high")
                .expect("turn")
                .events,
        );

        let sonnet_id = driver.resolve_model_identity("sonnet", None);
        assert_eq!(
            sonnet_id.source,
            agents::ModelIdentitySource::VerifiedRuntime
        );
        assert_eq!(sonnet_id.display_model_name(), "Sonnet 4.6");
        assert_eq!(
            driver
                .resolve_model_identity("opus", None)
                .display_model_name(),
            "Opus 5.5"
        );
    }

    #[test]
    fn v242_task_started_and_task_notification_emit_background_finished() {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-claude-task-notif-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let out_ok = dir.join("task_ok.output");
        std::fs::write(&out_ok, "VERIFY_OK\n[exited with code 0]\n").unwrap();
        let out_stop = dir.join("task_stop.output");
        std::fs::write(&out_stop, "polling...\n[killed]\n").unwrap();
        let out_fail = dir.join("task_fail.output");
        std::fs::write(&out_fail, "test result: FAILED\n[exited with code 1]\n").unwrap();
        let out_ok_str = out_ok.to_string_lossy().into_owned();
        let out_stop_str = out_stop.to_string_lossy().into_owned();
        let out_fail_str = out_fail.to_string_lossy().into_owned();

        let fake = fake(
            Arc::new(move |_, say| {
                say(assistant(
                    "msg_bg1",
                    json!({"type": "tool_use", "id": "toolu_bg1", "name": "Bash",
                           "input": {"command": "cargo test", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "user",
                    "session_id": "sess-bg",
                    "parent_tool_use_id": null,
                    "message": {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": "toolu_bg1",
                            "is_error": false,
                            "content": format!("Command running in background with ID: btask1. Output is being written to: {out_ok_str}.")
                        }]
                    }
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "btask1",
                    "tool_use_id": "toolu_bg1"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "btask1",
                    "tool_use_id": "toolu_bg1",
                    "status": "completed",
                    "output_file": out_ok_str,
                    "summary": "Background command completed"
                }));
                say(assistant(
                    "msg_bg2",
                    json!({"type": "tool_use", "id": "toolu_bg2", "name": "Bash",
                           "input": {"command": "sleep 60", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "btask2",
                    "tool_use_id": "toolu_bg2"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "btask2",
                    "tool_use_id": "toolu_bg2",
                    "status": "stopped",
                    "output_file": out_stop_str,
                    "summary": "Background command stopped"
                }));
                say(assistant(
                    "msg_bg3",
                    json!({"type": "tool_use", "id": "toolu_bg3", "name": "Bash",
                           "input": {"command": "pytest", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "btask3",
                    "tool_use_id": "toolu_bg3"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "btask3",
                    "tool_use_id": "toolu_bg3",
                    "status": "failed",
                    "output_file": out_fail_str,
                    "summary": "Background command failed"
                }));
                say(result("success", "Done.", false));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let events = collect(&session.send("run bg", "").expect("turn").events);

        let bg_done: Vec<&ToolEnd> = events
            .iter()
            .filter_map(|e| match e {
                Event::BackgroundFinished(end) => Some(end),
                _ => None,
            })
            .collect();
        assert_eq!(
            bg_done.len(),
            3,
            "expected 3 BackgroundFinished events: {events:?}"
        );
        assert_eq!(bg_done[0].id, "toolu_bg1");
        assert!(!bg_done[0].is_error);
        assert!(bg_done[0].output.contains("VERIFY_OK"));

        assert_eq!(bg_done[1].id, "toolu_bg2");
        assert!(!bg_done[1].is_error);
        assert!(crate::background::is_cancelled_output_marker(
            &bg_done[1].output
        ));

        assert_eq!(bg_done[2].id, "toolu_bg3");
        assert!(bg_done[2].is_error);
        assert!(bg_done[2].output.contains("FAILED"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v242_task_notification_fails_closed_on_unknown_status_and_unterminated_failure_tail() {
        let dir =
            std::env::temp_dir().join(format!("goshcoder-claude-failclosed-{}", now_epoch_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let out_unterminated_fail = dir.join("b_fail_tail.output");
        std::fs::write(
            &out_unterminated_fail,
            "running tests...\nTraceback (most recent call last):\nAssertionError: mismatch\nFAILED (failures=1)\n",
        )
        .unwrap();
        let out_tail_str = out_unterminated_fail.to_string_lossy().into_owned();

        let fake = fake(
            Arc::new(move |_, say| {
                say(assistant(
                    "msg_to",
                    json!({"type": "tool_use", "id": "toolu_to", "name": "Bash",
                           "input": {"command": "pytest", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "b_to",
                    "tool_use_id": "toolu_to"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "b_to",
                    "tool_use_id": "toolu_to",
                    "status": "timed_out",
                    "summary": "Background command timed out"
                }));

                say(assistant(
                    "msg_unk",
                    json!({"type": "tool_use", "id": "toolu_unk", "name": "Bash",
                           "input": {"command": "cargo test", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "b_unk",
                    "tool_use_id": "toolu_unk"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "b_unk",
                    "tool_use_id": "toolu_unk",
                    "status": "interrupted"
                }));

                say(assistant(
                    "msg_tail",
                    json!({"type": "tool_use", "id": "toolu_tail", "name": "Bash",
                           "input": {"command": "python -m unittest", "run_in_background": true}}),
                ));
                say(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "b_tail",
                    "tool_use_id": "toolu_tail"
                }));
                say(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "b_tail",
                    "tool_use_id": "toolu_tail",
                    "status": "completed",
                    "output_file": out_tail_str
                }));
                say(result("success", "Done.", false));
            }),
            None,
        );
        let driver = driver(&fake, None);
        let mut session = driver.open(&spec(Role::Coding)).expect("session");
        let events = collect(&session.send("run bg", "").expect("turn").events);

        let bg_done: Vec<&ToolEnd> = events
            .iter()
            .filter_map(|e| match e {
                Event::BackgroundFinished(end) => Some(end),
                _ => None,
            })
            .collect();
        assert_eq!(bg_done.len(), 3, "expected 3 BackgroundFinished events");
        assert_eq!(bg_done[0].id, "toolu_to");
        assert!(bg_done[0].is_error, "timed_out must fail closed");
        assert_eq!(bg_done[1].id, "toolu_unk");
        assert!(bg_done[1].is_error, "interrupted must fail closed");
        assert_eq!(bg_done[2].id, "toolu_tail");
        assert!(
            bg_done[2].is_error,
            "completed notification with failure markers in unterminated output tail must fail closed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
