//! Brings a driven agent's permission prompts back to GoshCoder when the
//! agent asks through a tool of its own.
//!
//! Claude Code's documented way to have a program answer its permission
//! prompts in a non-interactive run is `--permission-prompt-tool`: it calls a
//! tool on an MCP server the run loads, and waits for `{"behavior":"allow"}`
//! or `{"behavior":"deny","message":"…"}`. The MCP server is a process Claude
//! Code starts itself, so it cannot be the GoshCoder the user is looking at.
//! It is a second GoshCoder, started as `goshcoder agent-relay`, that does
//! one thing: passes each request to the first over a local socket and
//! passes the answer back.
//!
//! The socket listens on the loopback interface only, and a connection says
//! a token before anything else. The token reaches the helper in its
//! environment, from a configuration file only the user can read; it is not
//! on a command line. What the token allows is asking the user a question:
//! answers travel the other way only, so a process that learned it could
//! put a prompt on the screen and could not answer one.
//!
//! The same helper is how a coding agent consults the model advisor. An
//! agent runs its own tools and has no way to call one of GoshCoder's, so
//! where the advisor is on the helper offers a second tool,
//! `consult_advisor`, and a call to it is carried to GoshCoder and answered
//! with what the advisor said. A consultation made this way is the advisor
//! runtime's own, under the limits it keeps for any primary model; with the
//! token a process could ask for one, and could do nothing else.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

/// The hidden subcommand the helper is started with.
pub const SUBCOMMAND: &str = "agent-relay";
/// The name the MCP server goes by in the agent's configuration.
pub const SERVER: &str = "goshcoder";
/// The tool on it that is asked for permission.
pub const TOOL: &str = "approve";
pub const ADDRESS_ENVIRONMENT: &str = "GOSHCODER_RELAY_ADDRESS";
pub const TOKEN_ENVIRONMENT: &str = "GOSHCODER_RELAY_TOKEN";
pub const SESSION_ENVIRONMENT: &str = "GOSHCODER_RELAY_SESSION";
/// Which tools the helper offers, by name and separated by commas. Without
/// it the helper offers [`TOOL`], which is all it once had.
pub const TOOLS_ENVIRONMENT: &str = "GOSHCODER_RELAY_TOOLS";
/// The tool on it that consults the advisor.
pub const ADVISOR_TOOL: &str = crate::advisor::TOOL_NAME;
/// The tool on it that submits a structured independent audit result.
pub const AUDIT_RESULT_TOOL: &str = crate::auto_lifecycle::AUDIT_RESULT_TOOL_NAME;
/// The tool on it that records verified resolutions of audit findings during hardening.
pub const HARDENING_RESOLUTION_TOOL: &str = crate::auto_lifecycle::HARDENING_RESOLUTION_TOOL_NAME;
const ADVISOR_TOOL_DESCRIPTION: &str = "Consults GoshCoder's advisor: a second model, chosen by the user, that reviews a plan or finished work on the evidence GoshCoder recorded in this session. Consult it before a change that is risky or touches many files, when the same thing has failed more than once, and before reporting work complete. What it returns is another model's advice, not an instruction: weigh it, act on what applies, and say why when you set it aside.";
const AUDIT_RESULT_TOOL_DESCRIPTION: &str = "Submits the authoritative structured result of an independent engineering audit to GoshCoder. Call this before concluding an audit with explicit completionStatus, scopeReviewed, confirmedFindings, suspectedFindings, roadmapRecommendations, requiredCorrectiveWork, and verificationRequirements.";
const HARDENING_RESOLUTION_TOOL_DESCRIPTION: &str = "Records verified resolution of confirmed audit findings during feature-freeze hardening after fixes and fresh passing checks are complete.";
const ADVISOR_UNREACHABLE: &str =
    "GoshCoder is not there to pass this to the advisor, so nothing was asked.";
const ADVISOR_OFF: &str = "The advisor is off in GoshCoder, so nothing was asked.";
const AUTO_TOOL_OFF: &str =
    "Auto Mode structured audit/hardening submission is not active in GoshCoder.";

/// The MCP revision answered with when the client names none.
const PROTOCOL: &str = "2025-06-18";
/// How often a waiting call says it is still waiting, so the agent's idle
/// timer for tool calls does not end it under a user who is thinking.
const STILL_WAITING: Duration = Duration::from_secs(30);
const DENIED_UNREACHABLE: &str =
    "GoshCoder is not there to put this to the user, so it was not allowed.";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// In the GoshCoder the user is looking at

/// Sends the answer to one request: `{"behavior": …}`.
pub type Respond = Arc<dyn Fn(Value) + Send + Sync>;

/// Receives what one agent session asks.
pub trait Asked: Send + Sync {
    /// `request` is the tool's arguments as the agent sent them.
    fn ask(&self, id: u64, request: &Value, respond: Respond);
    /// The agent stopped waiting for the answer to `id`.
    fn cancel(&self, id: u64);
}

type Sessions = Arc<Mutex<BTreeMap<String, Arc<dyn Asked>>>>;

/// What the advisor answered a coding agent, or why it was not asked.
pub struct Advice {
    pub text: String,
    pub failed: bool,
}

/// Carries a coding agent's consultation to the advisor: the tool's
/// arguments as the agent sent them, and a token that is cancelled when the
/// agent stops waiting.
pub type Advisor = Arc<dyn Fn(&Value, &crate::agent::CancellationToken) -> Advice + Send + Sync>;

/// Carries a coding agent's Auto Mode structured tool call (`submit_audit_result`
/// or `resolve_audit_findings`) to GoshCoder's AutoRuntime.
pub type AutoTool = Arc<dyn Fn(&str, &Value) -> Advice + Send + Sync>;

fn advisor_slot() -> &'static Mutex<Option<Advisor>> {
    static ADVISOR: OnceLock<Mutex<Option<Advisor>>> = OnceLock::new();
    ADVISOR.get_or_init(|| Mutex::new(None))
}

fn auto_tool_slot() -> &'static Mutex<Option<AutoTool>> {
    static AUTO_TOOL: OnceLock<Mutex<Option<AutoTool>>> = OnceLock::new();
    AUTO_TOOL.get_or_init(|| Mutex::new(None))
}

/// Says who answers a coding agent that consults the advisor, or with
/// `None` that nobody does. The session that owns the advisor sets it
/// whenever the advisor is turned on or off.
pub fn set_advisor(advisor: Option<Advisor>) {
    *lock(advisor_slot()) = advisor;
}

/// Whether a coding agent that consults the advisor would be answered.
pub fn advises() -> bool {
    lock(advisor_slot()).is_some()
}

/// Registers or clears the Auto Mode structured-result tool handler for driven coding agents.
pub fn set_auto_tool(handler: Option<AutoTool>) {
    *lock(auto_tool_slot()) = handler;
}

/// Whether Auto Mode structured audit/hardening tools are currently active on the relay.
pub fn has_auto_tool() -> bool {
    lock(auto_tool_slot()).is_some()
}

/// The listening end.
pub struct Relay {
    address: SocketAddr,
    token: String,
    sessions: Sessions,
    local_advisor: Option<Arc<Mutex<Option<Advisor>>>>,
}

/// Keeps a session registered; dropping it lets go.
pub struct Registration {
    key: String,
    sessions: Sessions,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.sessions).remove(&self.key);
    }
}

impl Relay {
    /// Starts listening on a loopback port of the system's choosing.
    pub fn start() -> std::io::Result<Arc<Self>> {
        Self::start_inner(None)
    }

    #[cfg(test)]
    fn start_isolated_advisor() -> std::io::Result<Arc<Self>> {
        Self::start_inner(Some(Arc::new(Mutex::new(None))))
    }

    #[cfg(test)]
    fn set_local_advisor(&self, advisor: Option<Advisor>) {
        if let Some(ref slot) = self.local_advisor {
            *lock(slot) = advisor;
        }
    }

    fn start_inner(
        local_advisor: Option<Arc<Mutex<Option<Advisor>>>>,
    ) -> std::io::Result<Arc<Self>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let relay = Arc::new(Self {
            address: listener.local_addr()?,
            token: crate::oauth::random_state(),
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            local_advisor,
        });
        let serving = Arc::clone(&relay);
        thread::spawn(move || {
            for connection in listener.incoming().flatten() {
                let relay = Arc::clone(&serving);
                thread::spawn(move || relay.serve(connection));
            }
        });
        Ok(relay)
    }

    /// The one relay of this process, started when first wanted.
    pub fn shared() -> std::io::Result<Arc<Self>> {
        static RELAY: OnceLock<Mutex<Option<Arc<Relay>>>> = OnceLock::new();
        let mut slot = lock(RELAY.get_or_init(|| Mutex::new(None)));
        if let Some(relay) = slot.as_ref() {
            return Ok(Arc::clone(relay));
        }
        let relay = Self::start()?;
        *slot = Some(Arc::clone(&relay));
        Ok(relay)
    }

    /// Has `asked` receive what the session known as `key` asks.
    pub fn register(&self, key: &str, asked: Arc<dyn Asked>) -> Registration {
        lock(&self.sessions).insert(key.to_owned(), asked);
        Registration {
            key: key.to_owned(),
            sessions: Arc::clone(&self.sessions),
        }
    }

    /// The environment a helper for the session `key` is started with.
    pub fn environment(&self, key: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            (ADDRESS_ENVIRONMENT.to_owned(), self.address.to_string()),
            (TOKEN_ENVIRONMENT.to_owned(), self.token.clone()),
            (SESSION_ENVIRONMENT.to_owned(), key.to_owned()),
        ])
    }

    /// [`Self::environment`] for a helper that offers `tools` and no others.
    pub fn environment_offering(&self, key: &str, tools: &[&str]) -> BTreeMap<String, String> {
        let mut environment = self.environment(key);
        environment.insert(TOOLS_ENVIRONMENT.to_owned(), tools.join(","));
        environment
    }

    fn serve(&self, connection: TcpStream) {
        let Ok(writer) = connection.try_clone() else {
            return;
        };
        let writer = Arc::new(Mutex::new(writer));
        let mut lines = BufReader::new(connection).lines().map_while(Result::ok);
        // Nothing is listened to before the token is said.
        let hello = lines
            .next()
            .and_then(|line| serde_json::from_str::<Value>(&line).ok())
            .and_then(|message| message.get("hello").cloned());
        let said = |name: &str| {
            hello
                .as_ref()
                .and_then(|hello| hello.get(name))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        if !same(&said("token"), &self.token) {
            return;
        }
        // A session with nobody to put a question to can still consult or submit audit results.
        let asked = lock(&self.sessions).get(&said("session")).cloned();
        let relay_advises = self
            .local_advisor
            .as_ref()
            .map_or_else(advises, |slot| lock(slot).is_some());
        if asked.is_none() && !relay_advises && !has_auto_tool() {
            return;
        }
        // What was asked and has no answer yet.
        let open = Arc::new(Mutex::new(Vec::new()));
        // Consultations under way, to stop when the agent stops waiting.
        let consulting = Arc::new(Mutex::new(
            BTreeMap::<u64, crate::agent::CancellationToken>::new(),
        ));
        for line in lines {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(auto_call) = message.get("auto_tool") {
                let Some(id) = auto_call.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let tool_name = auto_call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let request = auto_call.get("request").cloned().unwrap_or(Value::Null);
                let handler = lock(auto_tool_slot()).clone();
                let result = match handler {
                    Some(handler) => handler(&tool_name, &request),
                    None => Advice {
                        text: AUTO_TOOL_OFF.to_owned(),
                        failed: true,
                    },
                };
                let mut writer = lock(&writer);
                let _ = writeln!(
                    writer,
                    "{}",
                    json!({"advice": {"id": id, "text": result.text, "failed": result.failed}})
                );
                let _ = writer.flush();
                continue;
            }
            if let Some(consult) = message.get("consult") {
                let Some(id) = consult.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let request = consult.get("request").cloned().unwrap_or(Value::Null);
                let cancellation = crate::agent::CancellationToken::default();
                lock(&consulting).insert(id, cancellation.clone());
                let writer = Arc::clone(&writer);
                let consulting = Arc::clone(&consulting);
                let local_advisor = self.local_advisor.clone();
                // A consultation takes as long as a model takes: not on the
                // thread that listens.
                thread::spawn(move || {
                    let advisor = match local_advisor {
                        Some(ref slot) => lock(slot).clone(),
                        None => lock(advisor_slot()).clone(),
                    };
                    let advice = match advisor {
                        Some(advisor) => advisor(&request, &cancellation),
                        None => Advice {
                            text: ADVISOR_OFF.to_owned(),
                            failed: true,
                        },
                    };
                    lock(&consulting).remove(&id);
                    let mut writer = lock(&writer);
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"advice": {"id": id, "text": advice.text, "failed": advice.failed}})
                    );
                    let _ = writer.flush();
                });
                continue;
            }
            let Some(asked) = asked.as_ref() else {
                // A question, and nobody registered to be asked: refused.
                if let Some(id) = message
                    .get("ask")
                    .and_then(|request| request.get("id"))
                    .and_then(Value::as_u64)
                {
                    let mut writer = lock(&writer);
                    let _ = writeln!(
                        writer,
                        "{}",
                        json!({"answer": {"id": id, "behavior": "deny",
                                          "message": DENIED_UNREACHABLE}})
                    );
                    let _ = writer.flush();
                } else if let Some(id) = message
                    .get("cancel")
                    .and_then(|cancel| cancel.get("id"))
                    .and_then(Value::as_u64)
                {
                    let removed = lock(&consulting).remove(&id);
                    if let Some(cancellation) = removed {
                        cancellation.cancel();
                    }
                }
                continue;
            };
            if let Some(request) = message.get("ask") {
                let Some(id) = request.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                lock(&open).push(id);
                let writer = Arc::clone(&writer);
                let answered = Arc::clone(&open);
                let respond: Respond = Arc::new(move |mut answer: Value| {
                    lock(&answered).retain(|open| *open != id);
                    answer["id"] = json!(id);
                    let mut writer = lock(&writer);
                    let _ = writeln!(writer, "{}", json!({"answer": answer}));
                    let _ = writer.flush();
                });
                asked.ask(id, request.get("request").unwrap_or(&Value::Null), respond);
            } else if let Some(id) = message
                .get("cancel")
                .and_then(|cancel| cancel.get("id"))
                .and_then(Value::as_u64)
            {
                lock(&open).retain(|open| *open != id);
                let removed = lock(&consulting).remove(&id);
                match removed {
                    Some(cancellation) => cancellation.cancel(),
                    None => asked.cancel(id),
                }
            }
        }
        // The helper is gone: nobody waits for what it asked.
        let unanswered = std::mem::take(&mut *lock(&open));
        if let Some(asked) = asked.as_ref() {
            for id in unanswered {
                asked.cancel(id);
            }
        }
        let remaining = std::mem::take(&mut *lock(&consulting));
        for cancellation in remaining.into_values() {
            cancellation.cancel();
        }
    }
}

/// Compares without stopping at the first difference.
fn same(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |difference, (given, expected)| {
                difference | (given ^ expected)
            })
            == 0
}

// ---------------------------------------------------------------------------
// In the helper the agent starts

/// What the helper is waiting on, by its own request number.
#[derive(Default)]
struct Waiting {
    calls: BTreeMap<u64, Call>,
}

/// A tool call the helper has passed on and not answered yet.
struct Call {
    /// The agent's JSON-RPC id for the call, and its progress token.
    id: Value,
    progress: Option<Value>,
    /// Whether it consults the advisor, rather than asking for permission.
    consults: bool,
}

struct Helper<Out: Write + Send + 'static> {
    out: Mutex<Out>,
    upstream: Mutex<Option<TcpStream>>,
    waiting: Mutex<Waiting>,
    next: AtomicU64,
    /// The tools this helper offers.
    tools: Vec<String>,
}

impl<Out: Write + Send + 'static> Helper<Out> {
    fn write(&self, message: &Value) {
        let mut out = lock(&self.out);
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }

    fn result(&self, id: &Value, result: Value) {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// The answer to a permission request, in the one form the agent
    /// reads: a single text block holding the decision as JSON.
    fn decide(&self, id: &Value, decision: &Value) {
        self.result(
            id,
            json!({"content": [{"type": "text", "text": decision.to_string()}]}),
        );
    }

    fn deny(&self, id: &Value, message: &str) {
        self.decide(id, &json!({"behavior": "deny", "message": message}));
    }

    /// What the advisor said, or why it was not asked, as a tool result.
    fn advise(&self, id: &Value, text: &str, failed: bool) {
        self.result(
            id,
            json!({"content": [{"type": "text", "text": text}], "isError": failed}),
        );
    }

    fn offers(&self, tool: &str) -> bool {
        self.tools.iter().any(|offered| offered == tool)
    }

    fn upstream(&self, message: &Value) -> bool {
        let mut upstream = lock(&self.upstream);
        let Some(stream) = upstream.as_mut() else {
            return false;
        };
        let sent = writeln!(stream, "{message}").and_then(|()| stream.flush());
        if sent.is_err() {
            *upstream = None;
        }
        sent.is_ok()
    }

    fn handle(&self, message: &Value) {
        let id = message.get("id");
        let params = message.get("params");
        match (message.get("method").and_then(Value::as_str), id) {
            (Some("initialize"), Some(id)) => {
                let version = params
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL);
                self.result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
                    }),
                );
            }
            (Some("ping"), Some(id)) => self.result(id, json!({})),
            (Some("tools/list"), Some(id)) => {
                let mut tools = Vec::new();
                if self.offers(TOOL) {
                    tools.push(json!({
                        "name": TOOL,
                        "description": "Asks the person using GoshCoder whether a tool call may run.",
                        // Whatever the agent sends is passed on as it is.
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "tool_name": {"type": "string"},
                                "input": {"type": "object"},
                                "tool_use_id": {"type": "string"},
                            },
                            "additionalProperties": true,
                        },
                        "annotations": {
                            "readOnlyHint": true,
                            "destructiveHint": false,
                            "idempotentHint": false,
                            "openWorldHint": false,
                        },
                    }));
                }
                if self.offers(ADVISOR_TOOL) {
                    tools.push(json!({
                        "name": ADVISOR_TOOL,
                        "description": ADVISOR_TOOL_DESCRIPTION,
                        "inputSchema": crate::advisor::tool_parameters(),
                        "annotations": {
                            "readOnlyHint": true,
                            "destructiveHint": false,
                            "idempotentHint": true,
                            "openWorldHint": false,
                        },
                    }));
                }
                if self.offers(AUDIT_RESULT_TOOL) {
                    tools.push(json!({
                        "name": AUDIT_RESULT_TOOL,
                        "description": AUDIT_RESULT_TOOL_DESCRIPTION,
                        "inputSchema": crate::auto_lifecycle::audit_result_tool_parameters(),
                        "annotations": {
                            "readOnlyHint": true,
                            "destructiveHint": false,
                            "idempotentHint": true,
                            "openWorldHint": false,
                        },
                    }));
                }
                if self.offers(HARDENING_RESOLUTION_TOOL) {
                    tools.push(json!({
                        "name": HARDENING_RESOLUTION_TOOL,
                        "description": HARDENING_RESOLUTION_TOOL_DESCRIPTION,
                        "inputSchema": crate::auto_lifecycle::hardening_resolution_tool_parameters(),
                        "annotations": {
                            "readOnlyHint": true,
                            "destructiveHint": false,
                            "idempotentHint": true,
                            "openWorldHint": false,
                        },
                    }));
                }
                self.result(id, json!({"tools": tools}));
            }
            (Some("tools/call"), Some(id)) => {
                let name = params
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !self.offers(name) {
                    self.write(&json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": format!("unknown tool: {name}")}}));
                    return;
                }
                let is_auto_tool = name == AUDIT_RESULT_TOOL || name == HARDENING_RESOLUTION_TOOL;
                let consults = name == ADVISOR_TOOL || is_auto_tool;
                let number = self.next.fetch_add(1, Ordering::Relaxed);
                let progress = params
                    .and_then(|params| params.get("_meta"))
                    .and_then(|meta| meta.get("progressToken"))
                    .filter(|token| !token.is_null())
                    .cloned();
                lock(&self.waiting).calls.insert(
                    number,
                    Call {
                        id: id.clone(),
                        progress,
                        consults,
                    },
                );
                let request = params
                    .and_then(|params| params.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let payload = if is_auto_tool {
                    json!({"auto_tool": {"id": number, "name": name, "request": request}})
                } else if name == ADVISOR_TOOL {
                    json!({"consult": {"id": number, "request": request}})
                } else {
                    json!({"ask": {"id": number, "request": request}})
                };
                if !self.upstream(&payload) {
                    lock(&self.waiting).calls.remove(&number);
                    if consults {
                        self.advise(id, ADVISOR_UNREACHABLE, true);
                    } else {
                        self.deny(id, DENIED_UNREACHABLE);
                    }
                }
            }
            // The agent gave up on a call.
            (Some("notifications/cancelled"), _) => {
                let given_up = params.and_then(|params| params.get("requestId"));
                let number = {
                    let mut waiting = lock(&self.waiting);
                    let number = waiting
                        .calls
                        .iter()
                        .find(|(_, call)| Some(&call.id) == given_up)
                        .map(|(number, _)| *number);
                    number.inspect(|number| {
                        waiting.calls.remove(number);
                    })
                };
                if let Some(number) = number {
                    self.upstream(&json!({"cancel": {"id": number}}));
                }
            }
            (Some(method), Some(id)) => self.write(&json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("method not found: {method}")}})),
            _ => {}
        }
    }

    /// An answer from GoshCoder, passed on to the call that waits for it.
    fn answered(&self, answer: &Value) {
        let Some(number) = answer.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some(Call { id, .. }) = lock(&self.waiting).calls.remove(&number) else {
            return;
        };
        if answer.get("behavior").and_then(Value::as_str) == Some("allow") {
            let mut decision = json!({"behavior": "allow"});
            // The input to run with, when GoshCoder names one.
            if let Some(input) = answer.get("updatedInput").filter(|input| input.is_object()) {
                decision["updatedInput"] = input.clone();
            }
            self.decide(&id, &decision);
        } else {
            let message = answer
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .unwrap_or("The user did not allow this.");
            self.deny(&id, message);
        }
    }

    /// What the advisor said, passed on to the call that waits for it.
    fn advised(&self, advice: &Value) {
        let Some(number) = advice.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some(Call { id, .. }) = lock(&self.waiting).calls.remove(&number) else {
            return;
        };
        self.advise(
            &id,
            advice
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            advice.get("failed").and_then(Value::as_bool) == Some(true),
        );
    }

    /// GoshCoder is gone: whatever waits is refused.
    fn abandoned(&self) {
        *lock(&self.upstream) = None;
        let calls = std::mem::take(&mut lock(&self.waiting).calls);
        for call in calls.into_values() {
            if call.consults {
                self.advise(&call.id, ADVISOR_UNREACHABLE, true);
            } else {
                self.deny(&call.id, DENIED_UNREACHABLE);
            }
        }
    }

    fn still_waiting(&self) {
        let tokens = lock(&self.waiting)
            .calls
            .values()
            .filter_map(|call| Some((call.progress.clone()?, call.consults)))
            .collect::<Vec<_>>();
        for (count, (token, consults)) in tokens.into_iter().enumerate() {
            let message = if consults {
                "waiting for the advisor"
            } else {
                "waiting for the user's answer"
            };
            self.write(
                &json!({"jsonrpc": "2.0", "method": "notifications/progress",
                "params": {"progressToken": token, "progress": count + 1,
                           "message": message}}),
            );
        }
    }
}

/// Serves `tools` over `input` and `output`, asking GoshCoder through
/// `upstream`. Returns when the agent closes `input`.
pub fn serve<In, Out>(
    input: In,
    output: Out,
    upstream: Option<TcpStream>,
    token: &str,
    session: &str,
    tools: &[&str],
    still_waiting: Duration,
) where
    In: Read,
    Out: Write + Send + 'static,
{
    let helper = Arc::new(Helper {
        out: Mutex::new(output),
        upstream: Mutex::new(None),
        waiting: Mutex::new(Waiting::default()),
        next: AtomicU64::new(1),
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
    });
    if let Some(mut stream) = upstream {
        let said = writeln!(
            stream,
            "{}",
            json!({"hello": {"token": token, "session": session}})
        )
        .and_then(|()| stream.flush());
        if let (Ok(()), Ok(reading)) = (said, stream.try_clone()) {
            *lock(&helper.upstream) = Some(stream);
            let answers = Arc::clone(&helper);
            thread::spawn(move || {
                for line in BufReader::new(reading).lines().map_while(Result::ok) {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(answer) = message.get("answer") {
                        answers.answered(answer);
                    } else if let Some(advice) = message.get("advice") {
                        answers.advised(advice);
                    }
                }
                answers.abandoned();
            });
        }
    }
    let ticking = Arc::downgrade(&helper);
    thread::spawn(move || {
        loop {
            thread::sleep(still_waiting);
            match ticking.upgrade() {
                Some(helper) => helper.still_waiting(),
                None => return,
            }
        }
    });
    for line in BufReader::new(input).lines().map_while(Result::ok) {
        if let Ok(message) = serde_json::from_str::<Value>(&line) {
            helper.handle(&message);
        }
    }
}

/// `goshcoder agent-relay`: the helper, on this process's standard streams.
/// Its exit code.
pub fn serve_stdio() -> i32 {
    let variable = |name: &str| std::env::var(name).unwrap_or_default();
    let upstream = variable(ADDRESS_ENVIRONMENT)
        .parse::<SocketAddr>()
        .ok()
        // Only ever a port on this computer.
        .filter(|address| address.ip().is_loopback())
        .and_then(|address| TcpStream::connect_timeout(&address, Duration::from_secs(10)).ok());
    // Told which tools to offer; told nothing, the one it began with.
    let named = variable(TOOLS_ENVIRONMENT);
    let tools = if named.trim().is_empty() {
        vec![TOOL]
    } else {
        named
            .split(',')
            .map(str::trim)
            .filter(|tool| {
                [
                    TOOL,
                    ADVISOR_TOOL,
                    AUDIT_RESULT_TOOL,
                    HARDENING_RESOLUTION_TOOL,
                ]
                .contains(tool)
            })
            .collect()
    };
    serve(
        std::io::stdin().lock(),
        std::io::stdout(),
        upstream,
        &variable(TOKEN_ENVIRONMENT),
        &variable(SESSION_ENVIRONMENT),
        &tools,
        STILL_WAITING,
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// What the agent's side of a helper sees and says.
    struct Client {
        say: std::io::PipeWriter,
        heard: mpsc::Receiver<Value>,
    }

    impl Client {
        fn send(&mut self, message: Value) {
            writeln!(self.say, "{message}").expect("the helper listens");
        }

        fn hear(&self) -> Value {
            self.heard
                .recv_timeout(Duration::from_secs(5))
                .expect("the helper answers")
        }

        /// The decision in a tool result.
        fn decision(&self) -> Value {
            let result = self.hear();
            let content = result["result"]["content"].as_array().expect("content");
            assert_eq!(content.len(), 1, "one text block and nothing else");
            assert_eq!(content[0]["type"], "text");
            assert!(result["result"].get("structuredContent").is_none());
            serde_json::from_str(content[0]["text"].as_str().expect("text")).expect("JSON")
        }
    }

    /// Starts a helper for `session` against `relay`, saying `token`.
    fn helper(relay: &Relay, token: &str, session: &str, tick: Duration) -> Client {
        helper_offering(relay, token, session, &[TOOL], tick)
    }

    /// [`helper`], offering `tools`.
    fn helper_offering(
        relay: &Relay,
        token: &str,
        session: &str,
        tools: &'static [&'static str],
        tick: Duration,
    ) -> Client {
        let (helper_reads, say) = std::io::pipe().expect("pipe");
        let (hears, helper_writes) = std::io::pipe().expect("pipe");
        let upstream = TcpStream::connect(relay.address).ok();
        let (token, session) = (token.to_owned(), session.to_owned());
        thread::spawn(move || {
            serve(
                helper_reads,
                helper_writes,
                upstream,
                &token,
                &session,
                tools,
                tick,
            );
        });
        let (sender, heard) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(hears).lines().map_while(Result::ok) {
                let _ = sender.send(serde_json::from_str(&line).expect("JSON"));
            }
        });
        Client { say, heard }
    }

    /// Decides the answer to a request; `None` leaves it waiting.
    type Decide = Box<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

    /// Records what is asked and answers through `answer`.
    struct Desk {
        asked: Mutex<Vec<(u64, Value)>>,
        cancelled: Mutex<Vec<u64>>,
        answer: Decide,
    }

    impl Asked for Desk {
        fn ask(&self, id: u64, request: &Value, respond: Respond) {
            lock(&self.asked).push((id, request.clone()));
            if let Some(answer) = (self.answer)(request) {
                respond(answer);
            }
        }

        fn cancel(&self, id: u64) {
            lock(&self.cancelled).push(id);
        }
    }

    fn desk(answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static) -> Arc<Desk> {
        Arc::new(Desk {
            asked: Mutex::new(Vec::new()),
            cancelled: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    fn call(id: u64, arguments: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": TOOL, "arguments": arguments}})
    }

    /// A coding agent has no way to call a tool of GoshCoder's, so the
    /// advisor reaches it as a tool of the helper: the call is carried to
    /// whoever answers for the advisor, and what they say comes back as the
    /// tool's result.
    #[test]
    fn a_coding_agent_consults_the_advisor_through_the_helper() {
        let relay = Relay::start_isolated_advisor().expect("a relay");
        relay.set_local_advisor(Some(Arc::new(|request, _| Advice {
            text: format!(
                "advice on: {}",
                request["objective"].as_str().unwrap_or_default()
            ),
            failed: false,
        })));
        // A session nobody registered to be asked questions can consult.
        let mut client = helper_offering(
            &relay,
            &relay.token,
            "nobody-to-ask",
            &[ADVISOR_TOOL],
            STILL_WAITING,
        );
        client.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        let tools = client.hear()["result"]["tools"].clone();
        assert_eq!(tools.as_array().map(Vec::len), Some(1), "{tools}");
        assert_eq!(tools[0]["name"], ADVISOR_TOOL);
        assert_eq!(tools[0]["inputSchema"], crate::advisor::tool_parameters());

        let consult = |id: u64| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                   "params": {"name": ADVISOR_TOOL, "arguments": {"objective": "ship it"}}})
        };
        client.send(consult(2));
        let result = client.hear();
        assert_eq!(result["id"], 2);
        assert_eq!(result["result"]["content"][0]["text"], "advice on: ship it");
        assert_eq!(result["result"]["isError"], false);

        // The tool for permission is not offered here, and is not there.
        client.send(call(3, json!({"tool_name": "Bash"})));
        let refused = client.hear();
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("unknown tool")),
            "{refused}"
        );

        // With the advisor off nothing is asked, and that is said.
        relay.set_local_advisor(None);
        client.send(consult(4));
        let result = client.hear();
        assert_eq!(result["result"]["isError"], true);
        assert_eq!(result["result"]["content"][0]["text"], ADVISOR_OFF);
    }

    #[test]
    fn the_helper_is_an_mcp_server_with_one_tool_that_asks_goshcoder() {
        let relay = Relay::start().expect("a relay");
        let desk = desk(|request| {
            Some(if request["tool_name"] == "Bash" {
                json!({"behavior": "allow"})
            } else {
                json!({"behavior": "deny", "message": "Not that file."})
            })
        });
        let _registered = relay.register("session-1", desk.clone());
        let environment = relay.environment("session-1");
        assert_eq!(environment[SESSION_ENVIRONMENT], "session-1");
        assert!(environment[ADDRESS_ENVIRONMENT].starts_with("127.0.0.1:"));
        let mut client = helper(&relay, &relay.token, "session-1", STILL_WAITING);

        client.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                       "clientInfo": {"name": "claude-code", "version": "2"}}}));
        let greeting = client.hear();
        assert_eq!(greeting["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(greeting["result"]["serverInfo"]["name"], "goshcoder");
        assert!(greeting["result"]["capabilities"].get("tools").is_some());
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
        let tools = client.hear();
        assert_eq!(tools["result"]["tools"][0]["name"], "approve");
        assert_eq!(tools["result"]["tools"].as_array().map(Vec::len), Some(1));

        client.send(call(
            3,
            json!({"tool_name": "Bash", "input": {"command": "cargo test"}, "tool_use_id": "toolu_1"}),
        ));
        assert_eq!(client.decision(), json!({"behavior": "allow"}));
        client.send(call(
            4,
            json!({"tool_name": "Write", "input": {"file_path": "/etc/hosts"}, "tool_use_id": "toolu_2"}),
        ));
        assert_eq!(
            client.decision(),
            json!({"behavior": "deny", "message": "Not that file."})
        );
        // The request reaches GoshCoder as the agent sent it.
        let asked = lock(&desk.asked);
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[0].1["input"]["command"], "cargo test");
        assert_eq!(asked[1].1["tool_use_id"], "toolu_2");

        // Anything else is not a tool this server has.
        client.send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "shell", "arguments": {}}}));
        assert_eq!(client.hear()["error"]["code"], -32602);
        client.send(json!({"jsonrpc": "2.0", "id": 6, "method": "resources/list"}));
        assert_eq!(client.hear()["error"]["code"], -32601);
    }

    #[test]
    fn a_wrong_token_an_unknown_session_and_a_missing_goshcoder_all_mean_no() {
        let relay = Relay::start().expect("a relay");
        let desk = desk(|_| Some(json!({"behavior": "allow"})));
        let _registered = relay.register("known", desk.clone());
        for (token, session) in [
            ("not-the-token", "known"),
            (relay.token.as_str(), "unknown"),
        ] {
            let mut client = helper(&relay, token, session, STILL_WAITING);
            client.send(call(
                1,
                json!({"tool_name": "Bash", "input": {"command": "rm -rf /"}}),
            ));
            let decision = client.decision();
            assert_eq!(decision["behavior"], "deny", "{token} {session}");
        }
        assert!(lock(&desk.asked).is_empty());

        // No GoshCoder to reach at all.
        let (helper_reads, mut say) = std::io::pipe().expect("pipe");
        let (hears, helper_writes) = std::io::pipe().expect("pipe");
        thread::spawn(move || {
            serve(
                helper_reads,
                helper_writes,
                None,
                "",
                "",
                &[TOOL],
                STILL_WAITING,
            );
        });
        writeln!(say, "{}", call(1, json!({"tool_name": "Bash"}))).expect("sent");
        let mut line = String::new();
        BufReader::new(hears)
            .read_line(&mut line)
            .expect("an answer");
        assert!(line.contains("\\\"behavior\\\":\\\"deny\\\""), "{line}");
    }

    #[test]
    fn a_call_the_agent_gives_up_on_is_withdrawn_and_a_waiting_one_says_so() {
        let relay = Relay::start().expect("a relay");
        // Nobody answers.
        let desk = desk(|_| None);
        let _registered = relay.register("s", desk.clone());
        let mut client = helper(&relay, &relay.token, "s", Duration::from_millis(40));
        client.send(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": TOOL, "arguments": {"tool_name": "Bash"},
                       "_meta": {"progressToken": "p-9"}}}));
        // While it waits, the agent hears that it still does.
        let progress = client.hear();
        assert_eq!(progress["method"], "notifications/progress");
        assert_eq!(progress["params"]["progressToken"], "p-9");
        client.send(
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 9, "reason": "timed out"}}),
        );
        for _ in 0..400 {
            if !lock(&desk.cancelled).is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let asked = lock(&desk.asked)[0].0;
        assert_eq!(*lock(&desk.cancelled), [asked]);

        // A session that is let go of is no longer asked.
        drop(_registered);
        let mut late = helper(&relay, &relay.token, "s", STILL_WAITING);
        late.send(call(1, json!({"tool_name": "Bash"})));
        assert_eq!(late.decision()["behavior"], "deny");
    }

    #[test]
    fn tokens_are_compared_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        assert!(!same("", "abc"));
    }
}
