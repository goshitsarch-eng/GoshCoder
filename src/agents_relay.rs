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

/// The listening end.
pub struct Relay {
    address: SocketAddr,
    token: String,
    sessions: Sessions,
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
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let relay = Arc::new(Self {
            address: listener.local_addr()?,
            token: crate::oauth::random_state(),
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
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
        let Some(asked) = lock(&self.sessions).get(&said("session")).cloned() else {
            return;
        };
        // What was asked and has no answer yet.
        let open = Arc::new(Mutex::new(Vec::new()));
        for line in lines {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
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
                asked.cancel(id);
            }
        }
        // The helper is gone: nobody waits for what it asked.
        let unanswered = std::mem::take(&mut *lock(&open));
        for id in unanswered {
            asked.cancel(id);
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
    /// The agent's JSON-RPC id for the call, and its progress token.
    calls: BTreeMap<u64, (Value, Option<Value>)>,
}

struct Helper<Out: Write + Send + 'static> {
    out: Mutex<Out>,
    upstream: Mutex<Option<TcpStream>>,
    waiting: Mutex<Waiting>,
    next: AtomicU64,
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
            (Some("tools/list"), Some(id)) => self.result(
                id,
                json!({"tools": [{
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
                }]}),
            ),
            (Some("tools/call"), Some(id)) => {
                let name = params
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name != TOOL {
                    self.write(&json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": format!("unknown tool: {name}")}}));
                    return;
                }
                let number = self.next.fetch_add(1, Ordering::Relaxed);
                let progress = params
                    .and_then(|params| params.get("_meta"))
                    .and_then(|meta| meta.get("progressToken"))
                    .filter(|token| !token.is_null())
                    .cloned();
                lock(&self.waiting)
                    .calls
                    .insert(number, (id.clone(), progress));
                let request = params
                    .and_then(|params| params.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::Null);
                if !self.upstream(&json!({"ask": {"id": number, "request": request}})) {
                    lock(&self.waiting).calls.remove(&number);
                    self.deny(id, DENIED_UNREACHABLE);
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
                        .find(|(_, (id, _))| Some(id) == given_up)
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
        let Some((id, _)) = lock(&self.waiting).calls.remove(&number) else {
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

    /// GoshCoder is gone: whatever waits is refused.
    fn abandoned(&self) {
        *lock(&self.upstream) = None;
        let calls = std::mem::take(&mut lock(&self.waiting).calls);
        for (id, _) in calls.into_values() {
            self.deny(&id, DENIED_UNREACHABLE);
        }
    }

    fn still_waiting(&self) {
        let tokens = lock(&self.waiting)
            .calls
            .values()
            .filter_map(|(_, progress)| progress.clone())
            .collect::<Vec<_>>();
        for (count, token) in tokens.into_iter().enumerate() {
            self.write(
                &json!({"jsonrpc": "2.0", "method": "notifications/progress",
                "params": {"progressToken": token, "progress": count + 1,
                           "message": "waiting for the user's answer"}}),
            );
        }
    }
}

/// Serves the permission tool over `input` and `output`, asking GoshCoder
/// through `upstream`. Returns when the agent closes `input`.
pub fn serve<In, Out>(
    input: In,
    output: Out,
    upstream: Option<TcpStream>,
    token: &str,
    session: &str,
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
                    if let Ok(message) = serde_json::from_str::<Value>(&line)
                        && let Some(answer) = message.get("answer")
                    {
                        answers.answered(answer);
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
    serve(
        std::io::stdin().lock(),
        std::io::stdout(),
        upstream,
        &variable(TOKEN_ENVIRONMENT),
        &variable(SESSION_ENVIRONMENT),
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
            serve(helper_reads, helper_writes, None, "", "", STILL_WAITING);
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
