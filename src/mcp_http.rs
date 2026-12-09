//! An MCP server reached over streamable HTTP: the transport of
//! [`crate::mcp_client`] for a server that is an address, not a program.
//!
//! Each message is a `POST`. A request is answered with JSON, or with an
//! event stream that carries the answer after whatever the server has to
//! say first; the stream is read only as far as the answer. The headers are
//! the ones in the configuration, with every request, and a redirect is not
//! followed, so that a token set for one address is never sent to another.
//! There is no sign-in flow: a server that answers 401 is said to want its
//! token in `headers`.
//!
//! A server that keeps sessions names one in `Mcp-Session-Id`, which goes
//! with every later request. One that has forgotten its session (it
//! restarted) is greeted again, once, and sent the request again: it did
//! not run it.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use reqwest::{
    blocking::Response,
    header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue},
};
use serde_json::{Value, json};

use crate::{
    agent::CancellationToken,
    agents_rpc::lock,
    mcp_client::{
        Deadline, Error, Events, MAX_FRAME_BYTES, NOTIFY_TIMEOUT, clean, protocol_of, serve,
    },
    mcp_config,
};

/// What `initialize` settled, sent with every later request.
#[derive(Clone, Default)]
struct HttpSession {
    /// `Mcp-Session-Id`, from a server that keeps sessions.
    id: Option<String>,
    protocol: Option<String>,
    /// What the session was opened with, to open another when the server
    /// has forgotten this one.
    greeting: Value,
}

pub(crate) struct HttpLink {
    client: reqwest::blocking::Client,
    url: String,
    /// The address as it may be shown: host and path.
    shown: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    session: Mutex<HttpSession>,
    next_id: AtomicU64,
    roots: Value,
    tools_changed: Arc<dyn Fn() + Send + Sync>,
}

/// How an HTTP exchange ended, before it is known whether to try again.
enum HttpFailure {
    /// The server no longer knows the session the request named.
    SessionGone,
    Failed(Error),
}

impl From<Error> for HttpFailure {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl HttpLink {
    pub(crate) fn new(
        url: &str,
        headers: &BTreeMap<String, String>,
        roots: Value,
        events: Events,
    ) -> Result<Self, Error> {
        // A redirect is not followed: it would hand the configured headers,
        // a token among them, to whatever address the server named.
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::Start("the HTTP client could not be set up".to_owned()))?;
        let headers = headers
            .iter()
            // The transport's own headers are not the configuration's to set.
            .filter(|(name, _)| {
                ![
                    "content-type",
                    "accept",
                    "mcp-session-id",
                    "mcp-protocol-version",
                ]
                .contains(&name.to_ascii_lowercase().as_str())
            })
            .map(|(name, value)| {
                Ok((
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| ())?,
                    HeaderValue::from_str(value).map_err(|_| ())?,
                ))
            })
            .collect::<Result<Vec<_>, ()>>()
            .map_err(|()| Error::Start("one of its headers cannot be sent".to_owned()))?;
        Ok(Self {
            client,
            url: url.to_owned(),
            shown: mcp_config::shown_url(url),
            headers,
            session: Mutex::new(HttpSession::default()),
            next_id: AtomicU64::new(1),
            roots,
            tools_changed: events.tools_changed,
        })
    }

    fn post(&self, body: &Value, deadline: Deadline, what: &str) -> Result<Response, Error> {
        let timeout = deadline.left(what)?;
        let session = lock(&self.session).clone();
        let mut request = self.client.post(&self.url).timeout(timeout);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        request = request
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(protocol) = &session.protocol {
            request = request.header("MCP-Protocol-Version", protocol);
        }
        if let Some(id) = &session.id {
            request = request.header("Mcp-Session-Id", id);
        }
        request.body(body.to_string()).send().map_err(|error| {
            if error.is_timeout() {
                deadline.missed(what)
            } else if error.is_connect() {
                Error::Start(format!("{} could not be reached", self.shown))
            } else {
                // Without the address: its query can hold a key.
                Error::Start(format!(
                    "the request to {} failed: {}",
                    self.shown,
                    clean(&error.without_url().to_string())
                ))
            }
        })
    }

    /// Sends one request and reads its answer, which is JSON or an event
    /// stream that carries it. Returns the result and the session id the
    /// answer came with.
    fn exchange(
        &self,
        id: u64,
        method: &str,
        params: &Value,
        deadline: Deadline,
    ) -> Result<(Value, Option<String>), HttpFailure> {
        let mut body = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if params.as_object().is_some_and(|params| !params.is_empty()) {
            body["params"] = params.clone();
        }
        let named_session = lock(&self.session).id.is_some();
        let response = self.post(&body, deadline, method)?;
        let status = response.status().as_u16();
        if status == 404 && named_session {
            return Err(HttpFailure::SessionGone);
        }
        if !(200..300).contains(&status) {
            return Err(self.refused(status, method).into());
        }
        let session = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|value| value.to_str().ok())
            .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
            .map(str::to_owned);
        let streamed = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
        let message = if streamed {
            self.read_stream(response, id, method, deadline)?
        } else {
            read_json(response, id, method, deadline)?
        };
        Ok((reply(&message)?, session))
    }

    /// What a status that is not success means.
    fn refused(&self, status: u16, method: &str) -> Error {
        match status {
            401 => Error::Start(format!(
                "{} answered 401 Unauthorized. GoshCoder has no sign-in flow for MCP servers: put the server's token in \"headers\" in mcp.json, for example \"Authorization\": \"Bearer ${{MY_TOKEN}}\"",
                self.shown
            )),
            403 => Error::Start(format!(
                "{} answered 403 Forbidden: the token in its \"headers\" is not allowed this",
                self.shown
            )),
            300..=399 => Error::Start(format!(
                "{} answered with a redirect (HTTP {status}), which is not followed: the headers set for one address are not sent to another. Give the server's own address",
                self.shown
            )),
            404 | 405 if method == "initialize" => Error::Start(format!(
                "{} answered HTTP {status} to an MCP request. Check the address; a server that only speaks the older SSE transport cannot be used",
                self.shown
            )),
            _ => Error::Protocol(format!(
                "{} answered HTTP {status} to `{method}`",
                self.shown
            )),
        }
    }

    /// Reads an event stream up to the answer to request `id`, serving what
    /// the server asks on the way.
    fn read_stream(
        &self,
        response: Response,
        id: u64,
        method: &str,
        deadline: Deadline,
    ) -> Result<Value, Error> {
        let mut reader = BufReader::new(response.take(MAX_FRAME_BYTES as u64));
        let mut data = String::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .map_err(|_| stream_ended(method, deadline))?;
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches(['\r', '\n']);
            if read > 0 && !text.is_empty() {
                if let Some(field) = text.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(field.strip_prefix(' ').unwrap_or(field));
                }
                continue;
            }
            // A blank line, or the end of the stream, ends an event.
            if !data.is_empty() {
                if let Ok(message) = serde_json::from_str::<Value>(&data)
                    && let Some(answer) = self.receive(message, id)
                {
                    return Ok(answer);
                }
                data.clear();
            }
            if read == 0 {
                return Err(stream_ended(method, deadline));
            }
        }
    }

    /// Takes one message of an answer. Returns it when it is the answer to
    /// request `id`; a request of the server's is served, and its notice
    /// that the tools changed is passed on.
    fn receive(&self, message: Value, id: u64) -> Option<Value> {
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id")) {
            (None, Some(answered)) if answered.as_u64() == Some(id) => Some(message),
            (Some(method), Some(asked)) if !asked.is_null() => {
                let send = |answer: Value| {
                    let _ = self.post(&answer, Deadline::after(NOTIFY_TIMEOUT), "an answer");
                };
                serve(
                    method,
                    &self.roots,
                    |result| send(json!({"jsonrpc": "2.0", "id": asked, "result": result})),
                    |why| {
                        send(json!({"jsonrpc": "2.0", "id": asked,
                            "error": {"code": -32601, "message": why}}));
                    },
                );
                None
            }
            (Some("notifications/tools/list_changed"), _) => {
                (self.tools_changed)();
                None
            }
            _ => None,
        }
    }

    /// Opens a session: `initialize`, then the notice that it is done.
    pub(crate) fn greet(&self, greeting: &Value, deadline: Deadline) -> Result<(), Error> {
        *lock(&self.session) = HttpSession {
            greeting: greeting.clone(),
            ..HttpSession::default()
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, session) = match self.exchange(id, "initialize", greeting, deadline) {
            Ok(answered) => answered,
            Err(HttpFailure::Failed(error)) => return Err(error),
            Err(HttpFailure::SessionGone) => {
                return Err(Error::Protocol(format!(
                    "{} answered HTTP 404 to `initialize`",
                    self.shown
                )));
            }
        };
        let protocol = protocol_of(&answer)?;
        {
            let mut held = lock(&self.session);
            held.id = session;
            held.protocol = Some(protocol);
        }
        // A server that accepted the greeting is used whether or not it
        // acknowledges this.
        let _ = self.post(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            Deadline::after(NOTIFY_TIMEOUT.min(deadline.left("initialize")?)),
            "notifications/initialized",
        );
        Ok(())
    }

    /// One request, by `deadline`. A server that has forgotten the session
    /// (it restarted) did not run the request: the session is opened again,
    /// once, and the request sent again.
    fn round_trip(
        &self,
        id: u64,
        method: &str,
        params: &Value,
        deadline: Deadline,
    ) -> Result<Value, Error> {
        match self.exchange(id, method, params, deadline) {
            Ok((answer, _)) => Ok(answer),
            Err(HttpFailure::Failed(error)) => Err(error),
            Err(HttpFailure::SessionGone) => {
                let greeting = lock(&self.session).greeting.clone();
                self.greet(&greeting, deadline)?;
                match self.exchange(id, method, params, deadline) {
                    Ok((answer, _)) => Ok(answer),
                    Err(HttpFailure::Failed(error)) => Err(error),
                    Err(HttpFailure::SessionGone) => Err(Error::Protocol(format!(
                        "{} keeps answering that it does not know the session",
                        self.shown
                    ))),
                }
            }
        }
    }

    pub(crate) fn request(
        link: &Arc<Self>,
        method: &str,
        params: Value,
        deadline: Deadline,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Value, Error> {
        let id = link.next_id.fetch_add(1, Ordering::Relaxed);
        let Some(cancellation) = cancellation else {
            return link.round_trip(id, method, &params, deadline);
        };
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        // A blocking read cannot be abandoned from outside, so the exchange
        // runs on a thread of its own and this one waits for its end or for
        // the turn's: the thread ends with its request, at the deadline at
        // the latest.
        let (wake, woken) = mpsc::channel();
        let done = wake.clone();
        let worker = Arc::clone(link);
        let name = method.to_owned();
        thread::spawn(move || {
            let _ = done.send(Some(worker.round_trip(id, &name, &params, deadline)));
        });
        let _watch = cancellation.on_cancel(move || {
            let _ = wake.send(None);
        });
        match woken.recv_timeout(deadline.left(method)? + Duration::from_secs(1)) {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                let teller = Arc::clone(link);
                thread::spawn(move || {
                    let _ = teller.post(
                        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                            "params": {"requestId": id, "reason": "cancelled by the user"}}),
                        Deadline::after(NOTIFY_TIMEOUT),
                        "notifications/cancelled",
                    );
                });
                Err(Error::Cancelled)
            }
            Err(_) => Err(deadline.missed(method)),
        }
    }

    /// Tells a server that keeps sessions that this one is over. Nothing
    /// waits for it.
    pub(crate) fn end_session(self: &Arc<Self>) {
        let session = lock(&self.session).clone();
        let Some(id) = session.id else {
            return;
        };
        let link = Arc::clone(self);
        thread::spawn(move || {
            let mut request = link.client.delete(&link.url).timeout(NOTIFY_TIMEOUT);
            for (name, value) in &link.headers {
                request = request.header(name, value);
            }
            if let Some(protocol) = &session.protocol {
                request = request.header("MCP-Protocol-Version", protocol);
            }
            let _ = request.header("Mcp-Session-Id", id).send();
        });
    }
}

/// Why an event stream gave no answer.
fn stream_ended(method: &str, deadline: Deadline) -> Error {
    if deadline.left(method).is_err() {
        deadline.missed(method)
    } else {
        Error::Protocol(format!(
            "the server ended its answer to `{method}` without answering"
        ))
    }
}

/// The answer to request `id` in a JSON body: the message itself, or the
/// one of a batch that carries the id.
fn read_json(
    response: Response,
    id: u64,
    method: &str,
    deadline: Deadline,
) -> Result<Value, Error> {
    let mut bytes = Vec::new();
    response
        .take(MAX_FRAME_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| stream_ended(method, deadline))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(Error::Protocol(format!(
            "the answer to `{method}` is larger than {} MiB",
            MAX_FRAME_BYTES >> 20
        )));
    }
    let answered = |message: &Value| message.get("id").and_then(Value::as_u64) == Some(id);
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Array(messages)) => messages.into_iter().find(answered),
        Ok(message) if answered(&message) => Some(message),
        _ => None,
    }
    .ok_or_else(|| {
        Error::Protocol(format!(
            "the server did not answer `{method}` with a JSON-RPC message"
        ))
    })
}

/// The result in an answer, or the error it carries.
fn reply(message: &Value) -> Result<Value, Error> {
    if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
        return Err(Error::Rpc {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: clean(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message"),
            ),
        });
    }
    message.get("result").cloned().ok_or_else(|| {
        Error::Protocol("the server's answer has neither a result nor an error".to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mcp_client::{
            Client, PROTOCOL_VERSION,
            test_support::{eventually, text_of},
        },
        mcp_config::{Server, Transport},
    };
    use serde_json::Map;
    use std::{
        io::Write,
        net::{TcpListener, TcpStream},
        path::Path,
        sync::atomic::AtomicBool,
        time::Instant,
    };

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

    struct Asked {
        method: String,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    struct Answer {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: String,
        after: Duration,
    }

    impl Answer {
        fn json(body: Value) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type", "application/json".to_owned())],
                body: body.to_string(),
                after: Duration::ZERO,
            }
        }

        fn events(messages: &[Value]) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type", "text/event-stream".to_owned())],
                body: messages
                    .iter()
                    .map(|message| format!("event: message\r\ndata: {message}\r\n\r\n"))
                    .collect(),
                after: Duration::ZERO,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: String::new(),
                after: Duration::ZERO,
            }
        }

        fn with(mut self, name: &'static str, value: &str) -> Self {
            self.headers.push((name, value.to_owned()));
            self
        }
    }

    /// An HTTP server that answers each request with what `respond` says,
    /// and keeps what it was asked. It stops listening when it is dropped.
    struct TestServer {
        url: String,
        asked: Arc<Mutex<Vec<Asked>>>,
        stopped: Arc<AtomicBool>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            // Wakes the accept, which then sees that it is over.
            let address = self
                .url
                .trim_start_matches("http://")
                .trim_end_matches("/mcp");
            let _ = TcpStream::connect(address);
        }
    }

    impl TestServer {
        fn new(respond: impl Fn(&Asked) -> Answer + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
            let url = format!("http://{}/mcp", listener.local_addr().expect("an address"));
            let asked = Arc::new(Mutex::new(Vec::new()));
            let record = Arc::clone(&asked);
            let respond = Arc::new(respond);
            let stopped = Arc::new(AtomicBool::new(false));
            let over = Arc::clone(&stopped);
            thread::spawn(move || {
                for stream in listener.incoming().map_while(Result::ok) {
                    if over.load(Ordering::Acquire) {
                        return;
                    }
                    let record = Arc::clone(&record);
                    let respond = Arc::clone(&respond);
                    thread::spawn(move || serve_one(stream, &record, respond.as_ref()));
                }
            });
            Self {
                url,
                asked,
                stopped,
            }
        }

        fn server(&self, headers: &[(&str, &str)]) -> Server {
            Server {
                name: "remote".to_owned(),
                transport: Transport::Http {
                    url: self.url.clone(),
                    headers: headers
                        .iter()
                        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                        .collect(),
                },
                start_timeout: Duration::from_secs(20),
                call_timeout: Duration::from_secs(20),
            }
        }

        /// The JSON-RPC methods asked for, in order.
        fn methods(&self) -> Vec<String> {
            lock(&self.asked)
                .iter()
                .map(|asked| {
                    asked.body["method"]
                        .as_str()
                        .map_or_else(|| asked.method.clone(), str::to_owned)
                })
                .collect()
        }
    }

    fn serve_one(
        mut stream: TcpStream,
        record: &Mutex<Vec<Asked>>,
        respond: &(dyn Fn(&Asked) -> Answer + Send + Sync),
    ) {
        let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let method = line
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length = headers
            .get("content-length")
            .and_then(|length| length.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("the body");
        let asked = Asked {
            method,
            headers,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        };
        let answer = respond(&asked);
        lock(record).push(asked);
        thread::sleep(answer.after);
        let mut response = format!(
            "HTTP/1.1 {} X\r\nConnection: close\r\nContent-Length: {}\r\n",
            answer.status,
            answer.body.len()
        );
        for (name, value) in &answer.headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str("\r\n");
        response.push_str(&answer.body);
        let _ = stream.write_all(response.as_bytes());
    }

    /// The answers every server gives: to the greeting, with the revision
    /// it speaks, and to notifications.
    fn greeted(asked: &Asked, version: &str) -> Option<Answer> {
        match asked.body["method"].as_str()? {
            "initialize" => Some(
                Answer::json(json!({"jsonrpc": "2.0", "id": asked.body["id"], "result": {
                    "protocolVersion": version, "capabilities": {"tools": {}},
                    "serverInfo": {"name": "remote", "version": "0"}}}))
                .with("Mcp-Session-Id", "session-1"),
            ),
            method if method.starts_with("notifications/") => Some(Answer::status(202)),
            _ => None,
        }
    }

    #[test]
    fn a_server_over_http_is_greeted_listed_and_called_with_its_headers() {
        let changed = Arc::new(AtomicBool::new(false));
        let server = TestServer::new(|asked| {
            if let Some(answer) = greeted(asked, "2025-03-26") {
                return answer;
            }
            let id = asked.body["id"].clone();
            match asked.body["method"].as_str() {
                // An event stream: the server's own messages come first.
                Some("tools/list") => Answer::events(&[
                    json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                    json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}),
                    json!({"jsonrpc": "2.0", "id": "srv-2", "method": "elicitation/create", "params": {}}),
                    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                        {"name": "search", "description": "Searches.", "inputSchema": {"type": "object"}}]}}),
                ]),
                Some("tools/call") => Answer::json(json!({"jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": "found it"}]}})),
                // The client's answers to the server's requests.
                _ => Answer::status(202),
            }
        });
        let configured = server.server(&[
            ("Authorization", "Bearer s3cret"),
            ("X-Team", "tools"),
            // The transport's own header is not the configuration's to set.
            ("Accept", "text/plain"),
        ]);
        let events = Events {
            tools_changed: {
                let changed = Arc::clone(&changed);
                Arc::new(move || changed.store(true, Ordering::Release))
            },
            closed: Arc::new(|_| {}),
        };
        let client = Client::connect(
            &configured,
            Path::new("/workspace"),
            Deadline::after(configured.start_timeout),
            events,
        )
        .expect("the server answers");
        let tools = client
            .list_tools(Deadline::after(Duration::from_secs(20)))
            .expect("tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "search");
        assert!(changed.load(Ordering::Acquire), "its notice was passed on");
        let found = call(&client, "search", json!({"query": "x"})).expect("a result");
        assert_eq!(text_of(&found), "found it");

        let asked = lock(&server.asked);
        // initialize, initialized, tools/list, the two answers, tools/call.
        assert_eq!(asked.len(), 6);
        for request in asked.iter() {
            assert_eq!(request.method, "POST");
            assert_eq!(request.headers["authorization"], "Bearer s3cret");
            assert_eq!(request.headers["x-team"], "tools");
            assert_eq!(
                request.headers["accept"],
                "application/json, text/event-stream"
            );
            assert_eq!(request.headers["content-type"], "application/json");
        }
        // The session and the revision the server answered with go with
        // everything after the greeting.
        assert!(!asked[0].headers.contains_key("mcp-session-id"));
        assert!(!asked[0].headers.contains_key("mcp-protocol-version"));
        assert_eq!(asked[0].body["params"]["protocolVersion"], PROTOCOL_VERSION);
        for request in &asked[1..] {
            assert_eq!(request.headers["mcp-session-id"], "session-1");
            assert_eq!(request.headers["mcp-protocol-version"], "2025-03-26");
        }
        // What the server asked was answered: its ping, and a refusal of
        // the elicitation.
        let answers = asked
            .iter()
            .filter(|request| request.body.get("method").is_none())
            .map(|request| &request.body)
            .collect::<Vec<_>>();
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0]["id"], "srv-1");
        assert_eq!(answers[0]["result"], json!({}));
        assert_eq!(answers[1]["id"], "srv-2");
        assert_eq!(answers[1]["error"]["code"], -32601);
        assert_eq!(
            asked[5].body["params"],
            json!({"name": "search", "arguments": {"query": "x"}})
        );
    }

    #[test]
    fn a_server_over_http_that_wants_a_sign_in_or_redirects_says_what_to_do() {
        let locked = TestServer::new(|_| Answer::status(401));
        let Err(Error::Start(why)) = connect(
            &locked.server(&[("Authorization", "Bearer old-s3cret")]),
            Path::new("/workspace"),
        ) else {
            panic!("a 401 is a failure to start");
        };
        assert!(why.contains("401") && why.contains("\"headers\""), "{why}");
        assert!(!why.contains("old-s3cret"), "{why}");

        // A redirect is not followed: the token would go with it.
        let elsewhere = TestServer::new(|_| Answer::json(json!({})));
        let target = elsewhere.url.clone();
        let moved = TestServer::new(move |_| Answer::status(307).with("Location", &target));
        let Err(Error::Start(why)) = connect(
            &moved.server(&[("Authorization", "Bearer s3cret")]),
            Path::new("/workspace"),
        ) else {
            panic!("a redirect is a failure to start");
        };
        assert!(why.contains("redirect"), "{why}");
        assert!(lock(&elsewhere.asked).is_empty(), "nothing followed it");

        // An address that is not an MCP endpoint.
        let other = TestServer::new(|_| Answer::status(405));
        let Err(Error::Start(why)) = connect(&other.server(&[]), Path::new("/workspace")) else {
            panic!("a 405 is a failure to start");
        };
        assert!(why.contains("405") && why.contains("SSE"), "{why}");

        // Nothing is listening, and the address's key is not in the error.
        let nowhere = Server {
            transport: Transport::Http {
                url: "http://127.0.0.1:9/mcp?key=s3cret".to_owned(),
                headers: BTreeMap::new(),
            },
            ..locked.server(&[])
        };
        let Err(error) = connect(&nowhere, Path::new("/workspace")) else {
            panic!("nothing answers there");
        };
        assert!(!error.to_string().contains("s3cret"), "{error}");
    }

    #[test]
    fn a_session_the_server_forgot_is_opened_again_and_the_call_sent_again() {
        let calls = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&calls);
        let server = TestServer::new(move |asked| {
            if let Some(answer) = greeted(asked, PROTOCOL_VERSION) {
                return answer;
            }
            // The first call finds the session gone, as after a restart.
            if counted.fetch_add(1, Ordering::Relaxed) == 0 {
                return Answer::status(404);
            }
            Answer::json(json!({"jsonrpc": "2.0", "id": asked.body["id"],
                "result": {"content": [{"type": "text", "text": "done"}]}}))
        });
        let client =
            connect(&server.server(&[]), Path::new("/workspace")).expect("the server answers");
        let result = call(&client, "work", json!({})).expect("the call is sent again");
        assert_eq!(text_of(&result), "done");
        assert_eq!(
            server.methods(),
            [
                "initialize",
                "notifications/initialized",
                "tools/call",
                "initialize",
                "notifications/initialized",
                "tools/call"
            ]
        );
    }

    #[test]
    fn a_call_over_http_stops_waiting_when_the_turn_is_cancelled() {
        let server = TestServer::new(|asked| {
            if let Some(answer) = greeted(asked, PROTOCOL_VERSION) {
                return answer;
            }
            // An answer that is a long time coming.
            let mut answer = Answer::json(json!({"jsonrpc": "2.0", "id": asked.body["id"],
                "result": {"content": []}}));
            if asked.body["method"] == "tools/call" {
                answer.after = Duration::from_secs(3);
            }
            answer
        });
        let client = Arc::new(
            connect(&server.server(&[]), Path::new("/workspace")).expect("the server answers"),
        );
        let cancellation = CancellationToken::default();
        let calling = {
            let client = Arc::clone(&client);
            let cancellation = cancellation.clone();
            thread::spawn(move || {
                client.call_tool("slow", Map::new(), Duration::from_secs(20), &cancellation)
            })
        };
        eventually("the call reaches the server", || {
            server.methods().iter().any(|method| method == "tools/call")
        });
        let started = Instant::now();
        cancellation.cancel();
        assert_eq!(calling.join().expect("returns"), Err(Error::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "it did not wait"
        );
        eventually("the server is told", || {
            lock(&server.asked).iter().any(|asked| {
                asked.body["method"] == "notifications/cancelled"
                    && asked.body["params"]["requestId"].is_u64()
            })
        });
    }
}
