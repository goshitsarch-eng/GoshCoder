//! JSON-RPC over a coding agent's standard streams, one message per line:
//! the transport Muse Code's session protocol, the Agent Client Protocol and
//! Codex's app-server share, and the one an MCP server started as a child
//! process speaks ([`crate::mcp_client`]). Requests of ours are matched to
//! their answers; the other side's requests and notifications go to a
//! handler.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

use crate::agents::{Failure, FailureKind};

const STDERR_TAIL: usize = 12;

/// What the agent and GoshCoder write to and read from. A child process in
/// production; a pair of pipes in tests.
pub struct Wire {
    pub input: Box<dyn Write + Send>,
    pub output: Box<dyn Read + Send>,
    pub errors: Option<Box<dyn Read + Send>>,
    pub child: Option<Child>,
}

/// Starts an agent.
pub type Launcher = Arc<dyn Fn() -> Result<Wire, Failure> + Send + Sync>;

/// Starts `program` with its streams piped and no console of GoshCoder's.
/// `not_installed` is what to say when the program is not there.
pub fn spawn(
    program: &Path,
    arguments: &[&str],
    name: &str,
    not_installed: &str,
) -> Result<Wire, Failure> {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process::detach_console(&mut command);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new(FailureKind::NotInstalled, not_installed)
        } else {
            Failure::other(format!(
                "{name} could not be started ({}): {error}",
                program.display()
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

/// The agent's refusal of a request.
#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    /// `error.data.reason`, where the agent gives one.
    pub reason: String,
    pub message: String,
}

impl RpcError {
    pub fn failure(&self, name: &str, doing: &str) -> Failure {
        let detail = if self.reason.is_empty() {
            self.message.clone()
        } else {
            format!("{} ({})", self.message, self.reason)
        };
        Failure::other(format!("{name} refused to {doing}: {detail}"))
    }
}

/// Something the agent sent that is not an answer to a request of ours.
pub enum Incoming<'a> {
    /// It wants an answer; see [`Connection::respond`].
    Request {
        id: &'a Value,
        method: &'a str,
        params: &'a Value,
    },
    Notification {
        method: &'a str,
        params: &'a Value,
    },
}

/// Receives the agent's requests and notifications, on the reader's thread.
pub type Handler = Arc<dyn Fn(&Connection, Incoming<'_>) + Send + Sync>;
/// Called once when the agent is gone, with what is known of why.
pub type Lost = Arc<dyn Fn(&Failure) + Send + Sync>;
type Answer = Box<dyn FnOnce(Result<Value, RpcError>) + Send>;

/// One running agent and the requests in flight on it.
pub struct Connection {
    name: String,
    /// Whether frames carry `"jsonrpc": "2.0"`. Codex's app-server leaves
    /// it out.
    tagged: bool,
    writer: Mutex<Box<dyn Write + Send>>,
    waiting: Mutex<BTreeMap<u64, Answer>>,
    next_request: AtomicU64,
    alive: AtomicBool,
    child: Mutex<Option<Child>>,
    stderr: Mutex<VecDeque<String>>,
}

impl Connection {
    pub fn start(
        wire: Wire,
        name: impl Into<String>,
        tagged: bool,
        handler: Handler,
        lost: Lost,
    ) -> Arc<Self> {
        let connection = Arc::new(Self {
            name: name.into(),
            tagged,
            writer: Mutex::new(wire.input),
            waiting: Mutex::new(BTreeMap::new()),
            next_request: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            child: Mutex::new(wire.child),
            stderr: Mutex::new(VecDeque::new()),
        });
        if let Some(errors) = wire.errors {
            let tail = Arc::clone(&connection);
            thread::spawn(move || {
                for line in lossy_lines(errors) {
                    let mut lines = lock(&tail.stderr);
                    if lines.len() >= STDERR_TAIL {
                        lines.pop_front();
                    }
                    lines.push_back(line);
                }
            });
        }
        let reader = Arc::clone(&connection);
        let output = wire.output;
        thread::spawn(move || {
            for line in lossy_lines(output) {
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    reader.receive(&message, &handler);
                }
            }
            reader.alive.store(false, Ordering::Release);
            // Nothing in flight will be answered.
            let abandoned = std::mem::take(&mut *lock(&reader.waiting));
            let failure = reader.gone();
            for (_, answer) in abandoned {
                answer(Err(RpcError {
                    code: 0,
                    reason: String::new(),
                    message: failure.message.clone(),
                }));
            }
            lost(&failure);
        });
        connection
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn frame(&self, mut message: Value) -> Value {
        if self.tagged {
            message["jsonrpc"] = json!("2.0");
        }
        message
    }

    fn write(&self, message: Value) -> Result<(), Failure> {
        let mut line = self.frame(message).to_string();
        line.push('\n');
        let mut writer = lock(&self.writer);
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|error| Failure::other(format!("{} is not listening: {error}", self.name)))
    }

    /// Sends a request whose answer is handed to `answer` when it comes,
    /// however long that is: a turn is one long request in some protocols.
    pub fn send(
        &self,
        method: &str,
        params: Value,
        answer: impl FnOnce(Result<Value, RpcError>) + Send + 'static,
    ) -> Result<(), Failure> {
        self.begin(method, params, answer).map(drop)
    }

    /// [`Self::send`], returning the id the request went out under: what a
    /// protocol's notice that the request is withdrawn names it by.
    pub fn begin(
        &self,
        method: &str,
        params: Value,
        answer: impl FnOnce(Result<Value, RpcError>) + Send + 'static,
    ) -> Result<u64, Failure> {
        if !self.alive() {
            return Err(self.gone());
        }
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        lock(&self.waiting).insert(id, Box::new(answer));
        let mut message = json!({"id": id, "method": method});
        // Empty parameters are left out, never sent as null.
        if params.as_object().is_some_and(|object| !object.is_empty()) {
            message["params"] = params;
        }
        if let Err(failure) = self.write(message) {
            lock(&self.waiting).remove(&id);
            return Err(failure);
        }
        Ok(id)
    }

    /// Stops waiting for the answer to a request sent with [`Self::begin`]:
    /// one that was withdrawn, whose answer nobody will read.
    pub fn forget(&self, id: u64) {
        lock(&self.waiting).remove(&id);
    }

    /// Sends a request and waits for its answer: the outer error is the
    /// transport's, the inner one the agent's.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Result<Value, RpcError>, Failure> {
        let (sender, receiver) = mpsc::channel();
        self.send(method, params, move |answer| {
            let _ = sender.send(answer);
        })?;
        receiver.recv_timeout(timeout).map_err(|_| {
            if self.alive() {
                Failure::protocol(format!(
                    "{} did not answer `{method}` within {} seconds.",
                    self.name,
                    timeout.as_secs()
                ))
            } else {
                self.gone()
            }
        })
    }

    /// [`Self::call`], with the agent's refusal as a failure.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        self.call(method, params, timeout)?
            .map_err(|error| error.failure(&self.name, method))
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), Failure> {
        let mut message = json!({"method": method});
        if params.as_object().is_some_and(|object| !object.is_empty()) {
            message["params"] = params;
        }
        self.write(message)
    }

    /// Answers a request of the agent's.
    pub fn respond(&self, id: &Value, result: Value) -> Result<(), Failure> {
        self.write(json!({"id": id, "result": result}))
    }

    /// Refuses a request of the agent's that GoshCoder does not serve.
    pub fn refuse(&self, id: &Value, message: &str) -> Result<(), Failure> {
        self.write(json!({"id": id, "error": {"code": -32601, "message": message}}))
    }

    /// Why the agent is not there, with what it last wrote to stderr.
    pub fn gone(&self) -> Failure {
        let tail = lock(&self.stderr)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if tail.trim().is_empty() {
            Failure::other(format!("{} stopped running.", self.name))
        } else {
            Failure::other(format!(
                "{} stopped running. Its last words:\n{tail}",
                self.name
            ))
        }
    }

    fn receive(&self, message: &Value, handler: &Handler) {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id");
        let empty = Value::Null;
        let params = message.get("params").unwrap_or(&empty);
        match (method, id) {
            // An answer to one of ours.
            (None, Some(id)) => {
                let Some(answer) = id.as_u64().and_then(|id| lock(&self.waiting).remove(&id))
                else {
                    return;
                };
                answer(match message.get("error") {
                    Some(error) => Err(RpcError {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                        reason: text(error.get("data"), "reason"),
                        message: text(Some(error), "message"),
                    }),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                });
            }
            (Some(method), Some(id)) => handler(self, Incoming::Request { id, method, params }),
            (Some(method), None) => handler(self, Incoming::Notification { method, params }),
            (None, None) => {}
        }
    }

    /// Asks the agent to leave by closing its input, and ends it if it
    /// stays.
    pub fn stop(&self) {
        self.alive.store(false, Ordering::Release);
        if let Some(mut child) = lock(&self.child).take() {
            thread::spawn(move || {
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                // The child can be a shell shim with the agent under it.
                crate::tools::kill_process_tree(&mut child);
                let _ = child.wait();
            });
        }
        // After the child is spoken for: a write the agent never reads holds
        // this lock until the process is gone. The old writer is dropped
        // outside the lock.
        let prev_writer = std::mem::replace(&mut *lock(&self.writer), Box::new(std::io::sink()));
        drop(prev_writer);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The lines of an agent's output. One that is not UTF-8 is read as well as it
/// can be: stopping there would close the pipe on a working agent.
pub fn lossy_lines(output: impl std::io::Read) -> impl Iterator<Item = String> {
    BufReader::new(output)
        .split(b'\n')
        .map_while(Result::ok)
        .map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            String::from_utf8_lossy(line).into_owned()
        })
}

/// `value[name]` as text, empty when it is not there or not text.
pub fn text(value: Option<&Value>, name: &str) -> String {
    value
        .and_then(|value| value.get(name))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
pub mod test_support {
    //! An agent in memory: it records every frame GoshCoder sends and
    //! answers through a closure.

    use super::*;

    pub type Send = Arc<dyn Fn(Value) + std::marker::Send + Sync>;
    pub type Respond = Arc<dyn Fn(&Value, &Send) + std::marker::Send + Sync>;

    pub struct FakeAgent {
        pub seen: Arc<Mutex<Vec<Value>>>,
        pub launcher: Launcher,
    }

    /// `tagged` adds `"jsonrpc": "2.0"` to what the agent sends.
    pub fn agent(tagged: bool, respond: Respond) -> FakeAgent {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let launcher: Launcher = Arc::new(move || {
            let (client_reads, agent_writes) = std::io::pipe().expect("pipe");
            let (agent_reads, client_writes) = std::io::pipe().expect("pipe");
            let agent_writes = Arc::new(Mutex::new(agent_writes));
            let send: Send = Arc::new(move |mut frame: Value| {
                if tagged {
                    frame["jsonrpc"] = json!("2.0");
                }
                let mut writer = lock(&agent_writes);
                let _ = writeln!(writer, "{frame}");
                let _ = writer.flush();
            });
            let record = Arc::clone(&record);
            let respond = Arc::clone(&respond);
            thread::spawn(move || {
                for line in BufReader::new(agent_reads).lines().map_while(Result::ok) {
                    let frame = serde_json::from_str::<Value>(&line).expect("a JSON frame");
                    lock(&record).push(frame.clone());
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
        FakeAgent { seen, launcher }
    }

    impl FakeAgent {
        pub fn frames(&self, method: &str) -> Vec<Value> {
            lock(&self.seen)
                .iter()
                .filter(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
                .cloned()
                .collect()
        }

        /// What GoshCoder answered to the agent's own requests.
        pub fn answers(&self) -> Vec<Value> {
            lock(&self.seen)
                .iter()
                .filter(|frame| frame.get("method").is_none())
                .cloned()
                .collect()
        }

        /// Waits for GoshCoder to have sent `method`.
        pub fn await_frame(&self, method: &str) -> Value {
            for _ in 0..400 {
                if let Some(frame) = self.frames(method).pop() {
                    return frame;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("GoshCoder never sent {method}");
        }

        /// Waits for GoshCoder to have answered `count` of the agent's
        /// requests.
        pub fn await_answers(&self, count: usize) -> Vec<Value> {
            for _ in 0..400 {
                let answers = self.answers();
                if answers.len() >= count {
                    return answers;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("GoshCoder answered fewer than {count} requests");
        }
    }
}
