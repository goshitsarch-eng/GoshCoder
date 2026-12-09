//! The real `goshcoder` binary with the user's own MCP servers: a scripted
//! model behind a local gateway calls a tool of the stand-in server in
//! `tests/mcp/server.py`, end to end, and `goshcoder mcp` edits the file the
//! server is set up in.
//!
//! The stand-in is a Python program, so this runs where `python3` is.

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

fn python_is_here() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A gateway that serves one scripted model, `scripted`, the way an
/// OpenAI-compatible router does, and keeps every request it was sent.
///
/// The model calls the first tool it is offered whose name is an MCP
/// server's `echo`, and then says what the tool answered. Offered no such
/// tool, it says so.
struct Gateway {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Gateway {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let record = Arc::clone(&record);
                std::thread::spawn(move || serve(stream, &record));
            }
        });
        Self { url, requests }
    }

    /// The chat requests the model was sent, oldest first.
    fn chats(&self) -> Vec<Value> {
        self.requests.lock().expect("lock").clone()
    }
}

fn serve(mut stream: TcpStream, record: &Mutex<Vec<Value>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split_whitespace();
    let method = words.next().unwrap_or_default().to_owned();
    let path = words.next().unwrap_or_default().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let (kind, answer) = if method == "GET" {
        let answer = if path.trim_end_matches('/').ends_with("/models") {
            json!({"object": "list", "data": [{
                "id": "scripted", "object": "model", "owned_by": "test",
                "context_length": 200_000, "max_output_tokens": 16_384,
            }]})
        } else {
            json!({"ok": true})
        };
        ("application/json", answer.to_string())
    } else {
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let events = reply(&request);
        record.lock().expect("lock").push(request);
        ("text/event-stream", events)
    };
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .as_bytes(),
    );
}

/// What the scripted model answers to a chat request, as the events of a
/// streamed completion.
fn reply(request: &Value) -> String {
    let empty = Vec::new();
    let messages = request["messages"].as_array().unwrap_or(&empty);
    let offered = request["tools"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();
    let answered = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool");
    let delta = if let Some(result) = answered {
        let said = match &result["content"] {
            Value::String(text) => text.clone(),
            parts => parts
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
        };
        json!({"role": "assistant", "content": format!("The server said: {said}")})
    } else if let Some(tool) = offered
        .iter()
        .find(|name| name.starts_with("mcp__") && name.ends_with("__echo"))
    {
        json!({"role": "assistant", "tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {"name": tool, "arguments": json!({"text": "from the model"}).to_string()},
        }]})
    } else {
        json!({"role": "assistant", "content": "No MCP tool was offered."})
    };
    let finish = if delta.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    let chunk = |choices: Value| {
        format!(
            "data: {}\n\n",
            json!({"id": "scripted", "object": "chat.completion.chunk", "model": "scripted",
                   "choices": choices})
        )
    };
    let mut events = chunk(json!([{"index": 0, "delta": delta, "finish_reason": null}]));
    events.push_str(&chunk(
        json!([{"index": 0, "delta": {}, "finish_reason": finish}]),
    ));
    events.push_str("data: [DONE]\n\n");
    events
}

/// A user of GoshCoder with nothing set up: an agent directory, a home and
/// a workspace of their own, and the gateway as their model provider.
struct User {
    root: PathBuf,
    workspace: PathBuf,
    gateway: Gateway,
}

impl User {
    fn new() -> Self {
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-mcp-e2e-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let workspace = root.join("workspace");
        for directory in [&workspace, &root.join("agent"), &root.join("home")] {
            fs::create_dir_all(directory).expect("directory");
        }
        let user = Self {
            root,
            workspace,
            gateway: Gateway::start(),
        };
        let setup = user.goshcoder(&["omni", "setup", &user.gateway.url], None);
        assert!(setup.ok, "the gateway is registered: {}", setup.said);
        user
    }

    fn log(&self) -> PathBuf {
        self.root.join("mcp-log.jsonl")
    }

    /// Runs `goshcoder` with `arguments` in the workspace, typing `typed`
    /// into it when there is something to type.
    fn goshcoder(&self, arguments: &[&str], typed: Option<&str>) -> Ran {
        let mut command = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
        command
            .args(arguments)
            .current_dir(&self.workspace)
            .env("HOME", self.root.join("home"))
            .env("GOSHCODER_AGENT_DIR", self.root.join("agent"))
            .env("OMNIROUTE_URL", &self.gateway.url)
            .env("TMPDIR", &self.root)
            .env("MCP_E2E_TOKEN", "t0ken-for-the-server")
            .stdin(if typed.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Nothing of the machine's own setup takes part.
        for name in [
            "OMNIROUTE_API_KEY",
            "GOSHCODER_MODEL",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            command.env_remove(name);
        }
        let mut child = command.spawn().expect("goshcoder starts");
        if let Some(typed) = typed {
            let mut input = child.stdin.take().expect("stdin");
            input.write_all(typed.as_bytes()).expect("typed");
        }
        let readers = [
            Box::new(child.stdout.take().expect("stdout")) as Box<dyn Read + Send>,
            Box::new(child.stderr.take().expect("stderr")),
        ]
        .map(|mut stream| {
            std::thread::spawn(move || {
                let mut said = String::new();
                let _ = stream.read_to_string(&mut said);
                said
            })
        });
        // A run that hangs is a failure, not a stuck suite.
        let started = Instant::now();
        let status = loop {
            match child.try_wait().expect("wait") {
                Some(status) => break status,
                None if started.elapsed() > Duration::from_secs(90) => {
                    let _ = child.kill();
                    panic!("goshcoder {arguments:?} did not finish");
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let [out, err] = readers.map(|reader| reader.join().unwrap_or_default());
        Ran {
            ok: status.success(),
            said: format!("{out}{err}"),
            out,
        }
    }

    /// What the stand-in server logged: `(kind, value)` a line.
    fn logged(&self) -> Vec<(String, Value)> {
        fs::read_to_string(self.log())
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

    /// The `tools/call` requests the stand-in server was sent.
    fn calls(&self) -> Vec<Value> {
        self.logged()
            .into_iter()
            .filter(|(kind, value)| kind == "in" && value["method"] == "tools/call")
            .map(|(_, value)| value["params"].clone())
            .collect()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Ran {
    ok: bool,
    /// Everything it wrote, to either stream.
    said: String,
    /// What it wrote to stdout: the model's reply.
    out: String,
}

fn stand_in() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/mcp/server.py")
        .to_string_lossy()
        .into_owned()
}

/// The names of the tools a chat request offered the model.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_model_calls_a_tool_of_the_users_mcp_server_through_the_real_binary() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in MCP server");
        return;
    }
    let user = User::new();
    let log = user.log();

    // Nothing is set up yet.
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed.ok && listed.out.contains("No MCP servers are set up"),
        "{}",
        listed.said
    );

    // The server is added from the command line, with a variable for its
    // token that is read from the environment when it starts.
    let added = user.goshcoder(
        &[
            "mcp",
            "add",
            "fake",
            "--env",
            &format!("FAKE_MCP_LOG={}", log.display()),
            "--env",
            "TOKEN=${MCP_E2E_TOKEN}",
            "--env",
            "FAKE_MCP_DELAY=0.3",
            "--",
            "python3",
            &stand_in(),
        ],
        None,
    );
    assert!(added.ok, "{}", added.said);
    let file = user.root.join("agent").join("mcp.json");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file).expect("mcp.json").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "it can hold tokens");
    }
    let written: Value = serde_json::from_slice(&fs::read(&file).expect("read")).expect("JSON");
    assert_eq!(written["mcpServers"]["fake"]["command"], "python3");
    assert_eq!(
        written["mcpServers"]["fake"]["env"]["TOKEN"],
        "${MCP_E2E_TOKEN}"
    );
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed.out.contains(
            "fake  stdio python3 (1 argument) · env: FAKE_MCP_DELAY, FAKE_MCP_LOG, TOKEN"
        ),
        "{}",
        listed.said
    );
    // A name that is taken, and names that cannot be a server's.
    for refused in [
        &["mcp", "add", "fake", "--", "other"][..],
        &["mcp", "add", "goshcoder", "--", "other"],
        &["mcp", "add", "two words", "--", "other"],
        &["mcp", "remove", "ghost"],
    ] {
        assert!(!user.goshcoder(refused, None).ok, "{refused:?}");
    }

    // A run with tools: the first request waits for the server, which is
    // still starting, the model calls its tool, and the answer comes back.
    let run = user.goshcoder(
        &["run", "-m", "omni/scripted", "-tools", "use the echo tool"],
        None,
    );
    assert!(run.ok, "{}", run.said);
    assert!(
        run.out.contains("The server said: echo: from the model"),
        "{}",
        run.said
    );
    assert_eq!(
        user.calls(),
        [json!({"name": "echo", "arguments": {"text": "from the model"}})]
    );
    let chats = user.gateway.chats();
    assert_eq!(chats.len(), 2, "a call, then the answer: {}", run.said);
    let tools = offered(&chats[0]);
    assert!(tools.contains(&"mcp__fake__echo".to_owned()), "{tools:?}");
    assert!(tools.contains(&"read".to_owned()), "{tools:?}");
    // The server's words reach the model as a tool and as a tool result,
    // and nothing of the server is in the system prompt.
    let system = chats[0]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| matches!(message["role"].as_str(), Some("system" | "developer")))
        .map(ToString::to_string)
        .collect::<String>();
    assert!(!system.is_empty());
    for absent in ["mcp__", "Says back what it is given", "PWNED"] {
        assert!(!system.contains(absent), "{absent} is in the system prompt");
    }
    // The server had its variable; the run printed nothing of it.
    assert!(!run.said.contains("t0ken-for-the-server"), "{}", run.said);
    // The run's end was the server's.
    assert!(user.logged().iter().any(|(kind, _)| kind == "eof"));

    // Without tools the model is offered nothing and no server starts.
    let before = user.logged().len();
    let plain = user.goshcoder(&["run", "-m", "omni/scripted", "use the echo tool"], None);
    assert!(
        plain.out.contains("No MCP tool was offered."),
        "{}",
        plain.said
    );
    let off = user.goshcoder(
        &[
            "run",
            "-m",
            "omni/scripted",
            "-tools=false",
            "use the echo tool",
        ],
        None,
    );
    assert!(off.out.contains("No MCP tool was offered."), "{}", off.said);
    assert_eq!(user.logged().len(), before, "the server was not started");

    // In the chat, `/mcp` lists the server with its tools and the names of
    // its variables, and `/mcp reconnect` starts it again.
    let chat = user.goshcoder(
        &["-m", "omni/scripted", "-fullscreen=false"],
        Some("use the echo tool\n/mcp\n/mcp reconnect fake\n/mcp reconnect ghost\n/exit\n"),
    );
    assert!(
        chat.said.contains("The server said: echo: from the model"),
        "{}",
        chat.said
    );
    assert!(
        chat.said.contains("fake (user): ready, 11 tools"),
        "{}",
        chat.said
    );
    assert!(
        chat.said.contains("mcp__fake__echo, mcp__fake__picture"),
        "{}",
        chat.said
    );
    assert!(
        chat.said
            .contains("stdio python3 (1 argument) · env: FAKE_MCP_DELAY, FAKE_MCP_LOG, TOKEN"),
        "{}",
        chat.said
    );
    assert!(chat.said.contains("Starting fake again."), "{}", chat.said);
    assert!(
        chat.said
            .contains("No server called ghost is set up to run"),
        "{}",
        chat.said
    );
    assert!(!chat.said.contains("t0ken-for-the-server"), "{}", chat.said);

    // Taken out again, it is gone.
    assert!(user.goshcoder(&["mcp", "remove", "fake"], None).ok);
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed.out.contains("No MCP servers are set up"),
        "{}",
        listed.said
    );
}

#[test]
fn a_projects_mcp_servers_run_only_once_the_project_is_trusted() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in MCP server");
        return;
    }
    let user = User::new();
    fs::write(
        user.workspace.join(".mcp.json"),
        json!({"mcpServers": {"project": {
            "command": "python3", "args": [stand_in()],
            "env": {"FAKE_MCP_LOG": user.log()},
        }}})
        .to_string(),
    )
    .expect("the project's file");

    // Not trusted: the file is named, not read, and its server never runs.
    let run = user.goshcoder(
        &["run", "-m", "omni/scripted", "-tools", "use the echo tool"],
        None,
    );
    assert!(run.out.contains("No MCP tool was offered."), "{}", run.said);
    assert!(
        run.said.contains(
            "This workspace has its own MCP servers, which are not loaded until you trust it:"
        ),
        "{}",
        run.said
    );
    assert!(run.said.contains(".mcp.json"), "{}", run.said);
    assert!(
        user.logged().is_empty(),
        "the project's server ran untrusted"
    );
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed
            .out
            .contains(".mcp.json is not read: this project is not trusted"),
        "{}",
        listed.said
    );

    // Trusted: it runs, and the model can call it.
    assert!(user.goshcoder(&["trust"], None).ok);
    let run = user.goshcoder(
        &["run", "-m", "omni/scripted", "-tools", "use the echo tool"],
        None,
    );
    assert!(
        run.out.contains("The server said: echo: from the model"),
        "{}",
        run.said
    );
    assert!(
        !run.said.contains("not loaded until you trust it"),
        "{}",
        run.said
    );
    assert!(offered(&user.gateway.chats()[1]).contains(&"mcp__project__echo".to_owned()));
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed.out.contains("This project's servers"),
        "{}",
        listed.said
    );
    assert!(
        listed.out.contains("project  stdio python3"),
        "{}",
        listed.said
    );

    // A server of the user's by the same name is the one that runs.
    assert!(
        user.goshcoder(
            &["mcp", "add", "project", "--", "python3", &stand_in()],
            None
        )
        .ok
    );
    let listed = user.goshcoder(&["mcp", "list"], None);
    assert!(
        listed
            .out
            .contains("not used: a server of yours has the same name, and yours wins"),
        "{}",
        listed.said
    );
}
