//! One connection to one MCP server (<https://modelcontextprotocol.io>), as
//! a client that uses its tools and nothing else of it.
//!
//! Two transports of the protocol are spoken:
//!
//! - **stdio**: the server is a child process, and each side writes one
//!   JSON-RPC message per line. The line protocol is the one the coding
//!   agents GoshCoder runs use, so the connection is
//!   [`crate::agents_rpc::Connection`]; what is added here is how the process
//!   is started (found on `PATH` as the agents are, no shell, a process
//!   group of its own) and ended (its whole group), and that its stderr is
//!   only ever kept as the last few lines of an error message.
//! - **Streamable HTTP** ([`crate::mcp_http`]): each message is a `POST`,
//!   answered with JSON or with an event stream that ends once the answer
//!   has come. The headers are the ones in the configuration; there is no
//!   sign-in flow.
//!
//! The older HTTP transport with a standing event stream ("SSE") is not
//! spoken. A blocking client cannot abandon a read of a stream that never
//! ends, so that transport would cost a thread and a connection that
//! nothing can stop for as long as GoshCoder runs.
//!
//! What a server may ask of this client: `ping`, and `roots/list`, which is
//! answered with the workspace. Everything else it asks for (sampling,
//! elicitation) is refused as an unknown method. Of its notifications only
//! `notifications/tools/list_changed` is acted on.
//!
//! Nothing here waits by looking again after a pause: a request blocks on a
//! channel that its answer, its deadline and the turn's cancellation all
//! end.

use std::{
    collections::BTreeMap,
    fmt,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use crate::{
    agent::CancellationToken,
    agents_rpc::{Connection, Handler, Incoming, Lost, RpcError, Wire, lock},
    markdown::sanitize_terminal_text,
    mcp_config::{Server, Transport},
    mcp_http::HttpLink,
};

/// The revision of the protocol asked for. A server that answers with
/// another is spoken to in the one it answered with.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// The longest line a server may write, and the largest HTTP answer read.
pub(crate) const MAX_FRAME_BYTES: usize = 64 << 20;
/// How much of a server's stderr is kept for an error message.
const STDERR_TAIL_BYTES: usize = 4 << 10;
const STDERR_TAIL_LINES: usize = 12;
/// How long a server that stopped is given to finish saying why.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(200);
/// How long a server asked to end is given before it is ended.
const CLOSE_GRACE: Duration = Duration::from_millis(300);
/// How long a message nobody waits on (a notification, the answer to a
/// server's request) may take over HTTP.
pub(crate) const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// Pages of `tools/list` followed before the listing is cut off.
const MAX_TOOL_PAGES: usize = 64;
/// Characters of a server's own words kept in an error message.
const MAX_ERROR_CHARS: usize = 2_000;

/// Why a server could not be used.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// It could not be started or reached; the words say why.
    Start(String),
    /// It did not answer within the time allowed.
    Timeout { what: String, allowed: Duration },
    /// It is not running any more; the words say what is known of why.
    Closed(String),
    /// It answered the request with an error of its own.
    Rpc { code: i64, message: String },
    /// The turn was stopped while it worked.
    Cancelled,
    /// What it sent is not the protocol.
    Protocol(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(words) | Self::Closed(words) | Self::Protocol(words) => {
                formatter.write_str(words)
            }
            Self::Timeout { what, allowed } if allowed.as_secs() == 0 => write!(
                formatter,
                "no answer to `{what}` within {} ms",
                allowed.as_millis()
            ),
            Self::Timeout { what, allowed } => write!(
                formatter,
                "no answer to `{what}` within {} seconds",
                allowed.as_secs()
            ),
            Self::Rpc { code, message } => {
                write!(
                    formatter,
                    "the server answered with an error: {message} (code {code})"
                )
            }
            Self::Cancelled => formatter.write_str("the call was cancelled"),
        }
    }
}

/// One tool as a server lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What a connection tells whoever opened it, from its own threads. Neither
/// may block.
#[derive(Clone)]
pub struct Events {
    /// The server said its list of tools changed.
    pub tools_changed: Arc<dyn Fn() + Send + Sync>,
    /// The server stopped without being asked to, and what is known of why.
    pub closed: Arc<dyn Fn(String) + Send + Sync>,
}

impl Events {
    /// For a connection nobody watches.
    pub fn ignored() -> Self {
        Self {
            tools_changed: Arc::new(|| {}),
            closed: Arc::new(|_| {}),
        }
    }
}

/// A server's own words, safe to show and of a bounded length.
pub(crate) fn clean(text: &str) -> String {
    let cleaned = sanitize_terminal_text(text);
    let cleaned = cleaned.trim();
    if cleaned.chars().count() <= MAX_ERROR_CHARS {
        return cleaned.to_owned();
    }
    let mut cut = cleaned.chars().take(MAX_ERROR_CHARS).collect::<String>();
    cut.push('…');
    cut
}

/// One server: its process, once started, or its address. Dropping it ends
/// the process and everything the process started.
pub struct Client {
    link: Link,
    /// Set before the connection is closed on purpose, so that its end is
    /// not reported as the server's failure.
    closing: Arc<AtomicBool>,
}

enum Link {
    Stdio(StdioLink),
    Http(Arc<HttpLink>),
}

impl Client {
    /// Starts (or reaches) `server` and greets it, by `deadline`.
    pub fn connect(
        server: &Server,
        workspace: &Path,
        deadline: Deadline,
        events: Events,
    ) -> Result<Self, Error> {
        // A client that fails to greet is dropped here, which ends it.
        let client = Self::open(server, workspace, events)?;
        client.greet(deadline)?;
        Ok(client)
    }

    /// Starts `server`'s program, or gets ready to reach its address,
    /// without waiting on it: nothing has been said to it yet
    /// ([`Self::greet`]). Whoever holds the client from here on can end the
    /// server, however far its start has come. `workspace` is the
    /// directory the server is told the session works in, and where a
    /// command without a `cwd` runs.
    pub fn open(server: &Server, workspace: &Path, events: Events) -> Result<Self, Error> {
        let closing = Arc::new(AtomicBool::new(false));
        let roots = roots(workspace);
        let link = match &server.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => Link::Stdio(StdioLink::start(
                &server.name,
                command,
                args,
                env,
                cwd.as_deref().unwrap_or(workspace),
                roots,
                events,
                Arc::clone(&closing),
            )?),
            Transport::Http { url, headers } => {
                Link::Http(Arc::new(HttpLink::new(url, headers, roots, events)?))
            }
            Transport::Sse { .. } => {
                return Err(Error::Start(
                    "it uses the older SSE transport, which GoshCoder's own client does not speak. If the server also answers streamable HTTP, give it \"type\": \"http\" and that address"
                        .to_owned(),
                ));
            }
        };
        Ok(Self { link, closing })
    }

    /// The protocol's greeting, by `deadline`: `initialize`, asking for
    /// [`PROTOCOL_VERSION`] and offering the workspace as roots and nothing
    /// else, then the notice that the client is ready.
    pub fn greet(&self, deadline: Deadline) -> Result<(), Error> {
        let greeting = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"roots": {"listChanged": false}},
            "clientInfo": {"name": "goshcoder", "version": env!("CARGO_PKG_VERSION")},
        });
        match &self.link {
            Link::Stdio(stdio) => {
                let answer = stdio.request("initialize", greeting, deadline, None)?;
                protocol_of(&answer)?;
                stdio
                    .connection
                    .notify("notifications/initialized", json!({}))
                    .map_err(|_| Error::Closed(stdio.gone()))
            }
            Link::Http(http) => http.greet(&greeting, deadline),
        }
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Deadline,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Value, Error> {
        match &self.link {
            Link::Stdio(stdio) => stdio.request(method, params, deadline, cancellation),
            Link::Http(http) => HttpLink::request(http, method, params, deadline, cancellation),
        }
    }

    /// Every tool the server lists, following its pages, by `deadline`. A
    /// server that has no `tools/list` has no tools.
    pub fn list_tools(&self, deadline: Deadline) -> Result<Vec<RemoteTool>, Error> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = match self.request("tools/list", params, deadline, None) {
                Err(Error::Rpc { code: -32601, .. }) if tools.is_empty() => break,
                page => page?,
            };
            for tool in page
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                else {
                    continue;
                };
                tools.push(RemoteTool {
                    name: name.to_owned(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema: tool.get("inputSchema").cloned().unwrap_or(Value::Null),
                });
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Calls one tool and returns the server's `tools/call` result as it
    /// sent it. Cancelling `cancellation` ends the wait at once and tells
    /// the server the call is withdrawn.
    pub fn call_tool(
        &self,
        tool: &str,
        arguments: Map<String, Value>,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Value, Error> {
        self.request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            Deadline::after(timeout),
            Some(cancellation),
        )
    }

    /// Whether the server can still be asked anything.
    pub fn alive(&self) -> bool {
        match &self.link {
            Link::Stdio(stdio) => stdio.connection.alive(),
            Link::Http(_) => !self.closing.load(Ordering::Acquire),
        }
    }

    /// Ends the connection: a child process is asked to leave and then
    /// ended with everything it started.
    pub fn close(&self) {
        self.begin_close();
        self.finish_close(Instant::now() + CLOSE_GRACE);
    }

    /// Ends several connections in the time one takes: all are asked to
    /// leave first, then each is ended.
    pub fn close_all(clients: &[Arc<Self>]) {
        for client in clients {
            client.begin_close();
        }
        let deadline = Instant::now() + CLOSE_GRACE;
        for client in clients {
            client.finish_close(deadline);
        }
    }

    fn begin_close(&self) {
        if self.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        match &self.link {
            Link::Stdio(stdio) => stdio.ask_to_leave(),
            Link::Http(http) => http.end_session(),
        }
    }

    fn finish_close(&self, deadline: Instant) {
        if let Link::Stdio(stdio) = &self.link {
            stdio.end(deadline);
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

/// When something must be done by, and the allowance that came from, for
/// saying so when it is not met.
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    at: Instant,
    allowed: Duration,
}

impl Deadline {
    /// `allowed` from now.
    pub fn after(allowed: Duration) -> Self {
        Self {
            at: Instant::now() + allowed,
            allowed,
        }
    }

    pub(crate) fn missed(&self, what: &str) -> Error {
        Error::Timeout {
            what: what.to_owned(),
            allowed: self.allowed,
        }
    }

    /// What is left of it for `what`, or the failure to meet it.
    pub(crate) fn left(&self, what: &str) -> Result<Duration, Error> {
        let left = self.at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(self.missed(what))
        } else {
            Ok(left)
        }
    }
}

/// The revision a server answered `initialize` with.
pub(crate) fn protocol_of(answer: &Value) -> Result<String, Error> {
    answer
        .get("protocolVersion")
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::Protocol(
                "the server answered `initialize` without a protocol version".to_owned(),
            )
        })
}

/// The answer to `roots/list`: the workspace.
fn roots(workspace: &Path) -> Value {
    let name = workspace
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match url::Url::from_file_path(workspace) {
        Ok(uri) => json!({"roots": [{"uri": uri.as_str(), "name": name}]}),
        Err(()) => json!({"roots": []}),
    }
}

/// Answers what a server asks of this client: `respond` sends a result,
/// `refuse` says the method is not one this client has.
pub(crate) fn serve(
    method: &str,
    roots: &Value,
    respond: impl FnOnce(Value),
    refuse: impl FnOnce(&str),
) {
    match method {
        "ping" => respond(json!({})),
        "roots/list" => respond(roots.clone()),
        other => refuse(&format!(
            "GoshCoder does not serve `{}` to an MCP server",
            clean(other)
        )),
    }
}

// ---------------------------------------------------------------------------
// A server that is a child process

/// The end of a server's stderr, kept for an error message.
#[derive(Default)]
struct Tail {
    state: Mutex<TailState>,
    drained: Condvar,
}

#[derive(Default)]
struct TailState {
    bytes: Vec<u8>,
    done: bool,
}

impl Tail {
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
        self.drained.notify_all();
    }

    /// The last lines, once the stream has ended or `grace` has passed,
    /// with nothing in them that could drive a terminal.
    fn text(&self, grace: Duration) -> Option<String> {
        let state = lock(&self.state);
        let (state, _) = self
            .drained
            .wait_timeout_while(state, grace, |state| !state.done)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = sanitize_terminal_text(&String::from_utf8_lossy(&state.bytes));
        let lines = text
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        let kept = &lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..];
        (!kept.is_empty()).then(|| kept.join("\n"))
    }
}

/// Passes a server's output on until one line of it is longer than a
/// message can be, and fails there instead of growing without bound.
struct Bounded<R> {
    inner: R,
    line: usize,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        match buffer[..read].iter().rposition(|byte| *byte == b'\n') {
            Some(newline) => self.line = read - newline - 1,
            None => self.line += read,
        }
        if self.line > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a line longer than an MCP message can be",
            ));
        }
        Ok(read)
    }
}

/// What ends the wait for an answer.
enum Wake {
    Answer(Result<Value, RpcError>),
    Cancelled,
}

struct StdioLink {
    connection: Arc<Connection>,
    child: Mutex<Option<Child>>,
    stderr: Arc<Tail>,
    /// Whether the server's output has ended, and what says so.
    ended: Arc<(Mutex<bool>, Condvar)>,
}

/// Where a command is: itself when it names a file, else the first of that
/// name on `PATH` (the server's own, when its `env` sets one), with the
/// extensions a Windows program may have, so that `npx` finds `npx.cmd`.
pub fn resolve_program(
    command: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<PathBuf, Error> {
    let named = Path::new(command);
    if named.is_absolute() {
        return Ok(named.to_path_buf());
    }
    if named.components().count() > 1 {
        return Ok(cwd.join(named));
    }
    let lookup = |name: &str| env.get(name).cloned().or_else(|| std::env::var(name).ok());
    crate::agents::find_on_path(command, &lookup).ok_or_else(|| {
        Error::Start(format!(
            "the command `{}` was not found on PATH",
            clean(command)
        ))
    })
}

impl StdioLink {
    #[allow(clippy::too_many_arguments)]
    fn start(
        name: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        roots: Value,
        events: Events,
        closing: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        let program = resolve_program(command, env, cwd)?;
        let mut process = Command::new(&program);
        process
            .args(args)
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::process::detach_console(&mut process);
        // A group of its own: Ctrl-C at the terminal is GoshCoder's to
        // handle, and ending the server ends what it started.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|error| {
            Error::Start(format!(
                "`{}` could not be started: {error}",
                clean(&program.to_string_lossy())
            ))
        })?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let mut errors = child.stderr.take().expect("piped stderr");

        let stderr = Arc::new(Tail::default());
        let tail = Arc::clone(&stderr);
        // Reading it also keeps a talkative server from stalling on a full
        // pipe.
        thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match errors.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => tail.push(&buffer[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            tail.finish();
        });

        let handler: Handler = {
            let tools_changed = Arc::clone(&events.tools_changed);
            Arc::new(move |connection, incoming| match incoming {
                Incoming::Request { id, method, .. } => serve(
                    method,
                    &roots,
                    |answer| {
                        let _ = connection.respond(id, answer);
                    },
                    |why| {
                        let _ = connection.refuse(id, why);
                    },
                ),
                Incoming::Notification { method, .. } => {
                    if method == "notifications/tools/list_changed" {
                        tools_changed();
                    }
                }
            })
        };
        let ended = Arc::new((Mutex::new(false), Condvar::new()));
        let lost: Lost = {
            let ended = Arc::clone(&ended);
            let stderr = Arc::clone(&stderr);
            Arc::new(move |_| {
                *lock(&ended.0) = true;
                ended.1.notify_all();
                if !closing.load(Ordering::Acquire) {
                    (events.closed)(gone_words(&stderr));
                }
            })
        };
        let connection = Connection::start(
            Wire {
                input: Box::new(input),
                output: Box::new(Bounded {
                    inner: output,
                    line: 0,
                }),
                // Kept here instead, bounded and cleaned.
                errors: None,
                // Ended here instead, with its whole group.
                child: None,
            },
            format!("The MCP server {name}"),
            true,
            handler,
            lost,
        );
        Ok(Self {
            connection,
            child: Mutex::new(Some(child)),
            stderr,
            ended,
        })
    }

    fn gone(&self) -> String {
        gone_words(&self.stderr)
    }

    fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Deadline,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Value, Error> {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let left = deadline.left(method)?;
        let (wake, woken) = mpsc::channel();
        let answered = wake.clone();
        let id = self
            .connection
            .begin(method, params, move |answer| {
                let _ = answered.send(Wake::Answer(answer));
            })
            .map_err(|_| Error::Closed(self.gone()))?;
        let _watch = cancellation.map(|token| {
            token.on_cancel(move || {
                let _ = wake.send(Wake::Cancelled);
            })
        });
        // The protocol's notice that nobody waits for the answer any more.
        // `initialize` may not be withdrawn; its caller ends the server.
        let withdraw = |reason: &str| {
            self.connection.forget(id);
            if method != "initialize" {
                let _ = self.connection.notify(
                    "notifications/cancelled",
                    json!({"requestId": id, "reason": reason}),
                );
            }
        };
        match woken.recv_timeout(left) {
            Ok(Wake::Answer(Ok(result))) => Ok(result),
            Ok(Wake::Answer(Err(_))) if !self.connection.alive() => Err(Error::Closed(self.gone())),
            Ok(Wake::Answer(Err(error))) => Err(Error::Rpc {
                code: error.code,
                message: clean(&error.message),
            }),
            Ok(Wake::Cancelled) => {
                withdraw("cancelled by the user");
                Err(Error::Cancelled)
            }
            Err(_) => {
                withdraw("timed out");
                Err(deadline.missed(method))
            }
        }
    }

    /// Closes the server's input, which is how a server on standard streams
    /// is told to leave.
    fn ask_to_leave(&self) {
        self.connection.stop();
    }

    /// Ends the server and what it started, once its output has ended or
    /// `deadline` has passed.
    fn end(&self, deadline: Instant) {
        let Some(mut child) = lock(&self.child).take() else {
            return;
        };
        let (ended, changed) = &*self.ended;
        let guard = lock(ended);
        let left = deadline.saturating_duration_since(Instant::now());
        drop(
            changed
                .wait_timeout_while(guard, left, |ended| !*ended)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // On Unix the group may hold more than the server, which can be
        // gone already; elsewhere a process that has left has no tree.
        if cfg!(unix) || !matches!(child.try_wait(), Ok(Some(_))) {
            crate::tools::kill_process_tree(&mut child);
        }
        let _ = child.wait();
    }
}

/// What to say of a server that stopped.
fn gone_words(stderr: &Tail) -> String {
    match stderr.text(STDERR_DRAIN_GRACE) {
        Some(tail) => format!("the server stopped running. Its last words:\n{tail}"),
        None => "the server stopped running".to_owned(),
    }
}

#[cfg(test)]
pub mod test_support {
    //! The stand-in MCP server in `tests/mcp/server.py`, for tests here and
    //! of what is built on a client.

    use super::*;
    use std::sync::atomic::AtomicU32;

    /// Whether the stand-in, a Python program, can run here.
    pub fn python_is_here() -> bool {
        cfg!(unix)
            && Command::new("python3")
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    }

    /// A directory of a test's own.
    pub fn scratch(label: &str) -> PathBuf {
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-mcp-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        directory
    }

    pub fn stand_in_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp/server.py")
    }

    /// The stand-in as a configured server called `name`, started with
    /// these variables.
    pub fn stand_in(name: &str, env: &[(&str, &str)]) -> Server {
        Server {
            name: name.to_owned(),
            transport: Transport::Stdio {
                command: "python3".to_owned(),
                args: vec![stand_in_path().to_string_lossy().into_owned()],
                env: env
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                cwd: None,
            },
            start_timeout: Duration::from_secs(20),
            call_timeout: Duration::from_secs(20),
        }
    }

    /// What the stand-in logged to `log`: `(kind, value)` of each line.
    pub fn logged(log: &Path) -> Vec<(String, Value)> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|line| {
                (
                    line["kind"].as_str().unwrap_or_default().to_owned(),
                    line["value"].clone(),
                )
            })
            .collect()
    }

    /// The messages of `method` the stand-in was sent.
    pub fn received(log: &Path, method: &str) -> Vec<Value> {
        logged(log)
            .into_iter()
            .filter(|(kind, value)| kind == "in" && value["method"] == method)
            .map(|(_, value)| value)
            .collect()
    }

    /// Waits for `ready` to hold, for a test that watches another thread
    /// or process; a test that would wait for ever fails instead.
    pub fn eventually(what: &str, ready: impl Fn() -> bool) {
        let started = Instant::now();
        while !ready() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "never happened: {what}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The text of a `tools/call` result.
    pub fn text_of(result: &Value) -> String {
        result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn connect(server: &Server, workspace: &Path) -> Result<Client, Error> {
        Client::connect(
            server,
            workspace,
            Deadline::after(server.start_timeout),
            Events::ignored(),
        )
    }

    fn call(client: &Client, tool: &str, arguments: Value) -> Result<Value, Error> {
        client.call_tool(
            tool,
            arguments.as_object().cloned().unwrap_or_default(),
            Duration::from_secs(20),
            &CancellationToken::default(),
        )
    }

    #[test]
    fn a_program_is_started_greeted_listed_and_called() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("stdio");
        let log = root.join("log.jsonl");
        let server = stand_in(
            "fake",
            &[
                ("FAKE_MCP_LOG", log.to_str().expect("a path")),
                ("MCP_TEST_VALUE", "from the configuration"),
                ("FAKE_MCP_PAGED", "1"),
            ],
        );
        let client = connect(&server, &root).expect("the server starts");

        // Every page of the listing is followed.
        let tools = client
            .list_tools(Deadline::after(Duration::from_secs(20)))
            .expect("tools");
        let names = tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "echo",
                "picture",
                "fail",
                "slow",
                "env",
                "where",
                "roots",
                "sample",
                "grow",
                "shout.loud",
                "vanish"
            ]
        );
        assert_eq!(tools[0].description, "Says back what it is given.");
        assert_eq!(tools[0].input_schema["required"], json!(["text"]));
        assert!(
            received(&log, "tools/list").len() > 1,
            "pages were followed"
        );

        let echoed = call(&client, "echo", json!({"text": "hi"})).expect("echo");
        assert_eq!(text_of(&echoed), "echo: hi");
        // Its environment is GoshCoder's plus what the configuration adds,
        // and it runs in the workspace when no directory is set.
        let value = call(&client, "env", json!({"name": "MCP_TEST_VALUE"})).expect("env");
        assert_eq!(text_of(&value), "from the configuration");
        let path = call(&client, "env", json!({"name": "PATH"})).expect("env");
        assert_ne!(text_of(&path), "(not set)");
        let place = call(&client, "where", json!({})).expect("where");
        assert_eq!(
            std::fs::canonicalize(text_of(&place)).expect("a directory"),
            std::fs::canonicalize(&root).expect("the workspace")
        );
        // A result the server marks as an error is still its result.
        let failed = call(&client, "fail", json!({})).expect("an answer");
        assert_eq!(failed["isError"], true);
        // An unknown tool is the server's own error.
        assert!(matches!(
            call(&client, "nothing", json!({})),
            Err(Error::Rpc { code: -32602, .. })
        ));

        let greeting = &received(&log, "initialize")[0]["params"];
        assert_eq!(greeting["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(greeting["clientInfo"]["name"], "goshcoder");
        assert_eq!(greeting["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
        // Roots are offered, and neither sampling nor elicitation.
        assert_eq!(
            greeting["capabilities"]
                .as_object()
                .expect("capabilities")
                .keys()
                .collect::<Vec<_>>(),
            ["roots"]
        );
        assert_eq!(received(&log, "notifications/initialized").len(), 1);

        // Closing ends the process: its input closes, then it is ended.
        assert!(client.alive());
        client.close();
        assert!(!client.alive());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_server_is_answered_its_ping_and_roots_and_refused_everything_else() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("serves");
        let client = connect(&stand_in("fake", &[]), &root).expect("the server starts");

        let roots = call(&client, "roots", json!({})).expect("roots");
        let answer: Value = serde_json::from_str(&text_of(&roots)).expect("the client's answer");
        let uri = answer["result"]["roots"][0]["uri"]
            .as_str()
            .expect("a root");
        assert!(uri.starts_with("file://"), "{uri}");
        assert!(
            uri.ends_with(
                root.file_name()
                    .and_then(|name| name.to_str())
                    .expect("a name")
            )
        );

        // Sampling is not served: the server is told the method is unknown.
        let sampled = call(&client, "sample", json!({})).expect("sample");
        let answer: Value = serde_json::from_str(&text_of(&sampled)).expect("the client's answer");
        assert_eq!(answer["error"]["code"], -32601);
        assert!(answer.get("result").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancelling_ends_the_wait_and_tells_the_server_and_so_does_a_deadline() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("cancel");
        let log = root.join("log.jsonl");
        let server = stand_in("fake", &[("FAKE_MCP_LOG", log.to_str().expect("a path"))]);
        let client = Arc::new(connect(&server, &root).expect("the server starts"));

        let cancellation = CancellationToken::default();
        let calling = {
            let client = Arc::clone(&client);
            let cancellation = cancellation.clone();
            thread::spawn(move || {
                client.call_tool("slow", Map::new(), Duration::from_secs(20), &cancellation)
            })
        };
        eventually("the call reaches the server", || {
            !received(&log, "tools/call").is_empty()
        });
        cancellation.cancel();
        assert_eq!(
            calling.join().expect("the call returns"),
            Err(Error::Cancelled)
        );
        // The server is told which request nobody waits for any more.
        let request = received(&log, "tools/call")[0]["id"].clone();
        eventually("the server hears of it", || {
            received(&log, "notifications/cancelled")
                .iter()
                .any(|notice| notice["params"]["requestId"] == request)
        });
        // A token that is already cancelled never reaches the server.
        assert_eq!(
            client.call_tool("slow", Map::new(), Duration::from_secs(20), &cancellation),
            Err(Error::Cancelled)
        );
        assert_eq!(received(&log, "tools/call").len(), 1);

        // A call that outlives what it is allowed is given up on, and the
        // server is told so too.
        let started = Instant::now();
        let late = client.call_tool(
            "slow",
            Map::new(),
            Duration::from_millis(300),
            &CancellationToken::default(),
        );
        assert!(matches!(late, Err(Error::Timeout { .. })), "{late:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        eventually("the server hears of the second", || {
            received(&log, "notifications/cancelled").len() == 2
        });
        // The server is still there for the next call.
        assert_eq!(
            text_of(&call(&client, "echo", json!({"text": "still here"})).expect("echo")),
            "echo: still here"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_server_that_does_not_start_says_why_without_its_escape_codes() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("fails");
        // It leaves at once: its last words are the reason, cleaned.
        let leaves = stand_in(
            "fake",
            &[
                ("FAKE_MCP_EXIT", "1"),
                ("FAKE_MCP_STDERR", "no key\u{1b}[31m in red\u{1b}[0m\u{7}"),
            ],
        );
        let Err(Error::Closed(why)) = connect(&leaves, &root) else {
            panic!("a server that exits does not start");
        };
        assert!(why.contains("no key in red"), "{why}");
        assert!(!why.contains('\u{1b}') && !why.contains('\u{7}'), "{why:?}");

        // It never answers: the start is given up on when its time is up.
        let mut silent = stand_in("fake", &[("FAKE_MCP_HANG", "1")]);
        silent.start_timeout = Duration::from_millis(400);
        let started = Instant::now();
        assert!(matches!(
            connect(&silent, &root),
            Err(Error::Timeout { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(10));

        // It is not there.
        let mut missing = stand_in("fake", &[]);
        missing.transport = Transport::Stdio {
            command: "goshcoder-no-such-mcp-server".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        };
        let Err(Error::Start(why)) = connect(&missing, &root) else {
            panic!("a command that is not installed does not start");
        };
        assert!(
            why.contains("goshcoder-no-such-mcp-server") && why.contains("PATH"),
            "{why}"
        );

        // The older transport is said not to be spoken.
        let sse = Server {
            transport: Transport::Sse {
                url: "http://127.0.0.1:9/sse".to_owned(),
                headers: BTreeMap::new(),
            },
            ..stand_in("events", &[])
        };
        let Err(Error::Start(why)) = connect(&sse, &root) else {
            panic!("SSE is not spoken");
        };
        assert!(why.contains("SSE"), "{why}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_server_that_stops_is_reported_with_its_last_words() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("vanish");
        let reported = Arc::new(Mutex::new(Vec::new()));
        let events = Events {
            tools_changed: Arc::new(|| {}),
            closed: {
                let reported = Arc::clone(&reported);
                Arc::new(move |why| lock(&reported).push(why))
            },
        };
        let server = stand_in("fake", &[]);
        let client = Client::connect(
            &server,
            &root,
            Deadline::after(server.start_timeout),
            events,
        )
        .expect("the server starts");
        let Err(Error::Closed(why)) = call(&client, "vanish", json!({})) else {
            panic!("the call fails when the server goes");
        };
        assert!(
            why.contains("stopped running") && why.contains("going away"),
            "{why}"
        );
        eventually("the end is reported", || !lock(&reported).is_empty());
        assert!(lock(&reported)[0].contains("going away"));
        assert!(!client.alive());
        // Nothing more can be asked of it.
        assert!(matches!(
            call(&client, "echo", json!({"text": "x"})),
            Err(Error::Closed(_))
        ));
        // Closing one that is gone already reports nothing more.
        client.close();
        assert_eq!(lock(&reported).len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn ending_a_server_ends_what_it_started_too() {
        if !python_is_here() {
            eprintln!("skipped: no python3 for the stand-in MCP server");
            return;
        }
        let root = scratch("group");
        let pids = root.join("pids");
        // A wrapper, as `npx` is one: it starts something beside the server
        // and then becomes the server.
        let script = format!(
            "sleep 300 & echo $! > '{pids}'; echo $$ >> '{pids}'; exec python3 '{server}'",
            pids = pids.display(),
            server = stand_in_path().display()
        );
        let server = Server {
            transport: Transport::Stdio {
                command: "sh".to_owned(),
                args: vec!["-c".to_owned(), script],
                env: BTreeMap::new(),
                cwd: None,
            },
            ..stand_in("wrapped", &[])
        };
        let client = connect(&server, &root).expect("the server starts");
        assert_eq!(
            text_of(&call(&client, "echo", json!({"text": "x"})).expect("echo")),
            "echo: x"
        );
        let running = std::fs::read_to_string(&pids)
            .expect("the pids")
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(running.len(), 2);
        let alive = |pid: &str| {
            Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        assert!(running.iter().all(|pid| alive(pid)));
        // Dropped, not closed: a client that goes takes its server along.
        drop(client);
        eventually("the server and what it started are gone", || {
            running.iter().all(|pid| !alive(pid))
        });
        let _ = std::fs::remove_dir_all(root);
    }
}
