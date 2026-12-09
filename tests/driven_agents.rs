//! The real `goshcoder` binary driving the stand-in agents in
//! `tests/agents/programs`: every interface end to end, including the helper
//! process that brings Claude Code's permission prompts back.
//!
//! The stand-ins are Python programs, so this runs where `python3` is.

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

/// `(provider, the program its agent is started as)`.
const AGENTS: [(&str, &str); 4] = [
    ("muse-code", "muse"),
    ("antigravity", "agy"),
    ("codex-cli", "codex"),
    ("claude-code", "claude"),
];

fn python_is_here() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

struct Run {
    output: String,
    workspace: PathBuf,
    root: PathBuf,
}

impl Run {
    fn file(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.workspace.join(name)).ok()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// One request to a plan review's page, answered with the response's body.
fn review(address: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(address).expect("the review server");
    stream.write_all(request.as_bytes()).expect("sent");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

/// Answers the plan review at `address` as its page would: `approve`, or
/// `deny` with `feedback`.
fn decide(address: &str, action: &str, feedback: &str) {
    let page = review(
        address,
        &format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"),
    );
    let token = page
        .split("name=\"token\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the page's token");
    let body = format!(
        "token={token}&action={action}&feedback={}",
        feedback.replace(' ', "+")
    );
    let answer = review(
        address,
        &format!(
            "POST /api/decision HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

/// Runs `goshcoder run` with `arguments` in a workspace of its own, with the
/// stand-ins first on `PATH`.
fn goshcoder(arguments: &[&str], environment: &[(&str, &str)]) -> Run {
    goshcoder_reviewing(arguments, environment, &[])
}

/// [`goshcoder`], answering each plan review the run opens with the next of
/// `decisions`: `(action, feedback)`.
fn goshcoder_reviewing(
    arguments: &[&str],
    environment: &[(&str, &str)],
    decisions: &[(&str, &str)],
) -> Run {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "goshcoder-driven-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let workspace = root.join("workspace");
    for directory in [&workspace, &root.join("agent"), &root.join("home")] {
        fs::create_dir_all(directory).expect("directory");
    }
    fs::write(workspace.join("notes.txt"), "notes\n").expect("a file");
    let stand_ins = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agents/programs");
    let path = std::env::join_paths(std::iter::once(stand_ins).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("PATH");
    let mut command = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
    command
        .arg("run")
        .args(arguments)
        .current_dir(&workspace)
        .env("PATH", path)
        .env("HOME", root.join("home"))
        .env("GOSHCODER_AGENT_DIR", root.join("agent"))
        .env("TMPDIR", &root)
        // No browser is opened for a review: the test is the reviewer.
        .env("BROWSER", "true")
        .envs(environment.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Nothing of the machine's own agents or keys takes part.
    for name in [
        "GOSHCODER_MUSE_BIN",
        "GOSHCODER_AGY_BIN",
        "GOSHCODER_CODEX_BIN",
        "GOSHCODER_CLAUDE_BIN",
        "META_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        command.env_remove(name);
    }
    let mut child = command.spawn().expect("goshcoder starts");
    // What it says, as it says it: a review's address is in there.
    let said = Arc::new(Mutex::new(String::new()));
    let readers = [
        Box::new(child.stdout.take().expect("stdout")) as Box<dyn Read + Send>,
        Box::new(child.stderr.take().expect("stderr")),
    ]
    .map(|stream| {
        let said = Arc::clone(&said);
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let mut said = said.lock().expect("lock");
                said.push_str(&line);
                said.push('\n');
            }
        })
    });
    // A run that hangs is a failure, not a stuck suite.
    let started = Instant::now();
    let mut decided = 0;
    loop {
        // Each review announces its own address.
        let addresses = said
            .lock()
            .expect("lock")
            .lines()
            .filter_map(|line| line.trim().strip_prefix("http://"))
            .map(|address| address.trim_end_matches('/').to_owned())
            .collect::<Vec<_>>();
        if let (Some(address), Some((action, feedback))) =
            (addresses.get(decided), decisions.get(decided))
        {
            decide(address, action, feedback);
            decided += 1;
        }
        match child.try_wait().expect("wait") {
            Some(_) => break,
            None if started.elapsed() > Duration::from_secs(90) => {
                let _ = child.kill();
                panic!(
                    "goshcoder {arguments:?} did not finish: {}",
                    said.lock().expect("lock")
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    for reader in readers {
        let _ = reader.join();
    }
    let output = said.lock().expect("lock").clone();
    Run {
        output,
        workspace,
        root,
    }
}

#[test]
fn each_agent_does_the_work_with_its_own_tools_and_goshcoder_shows_it() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        let run = goshcoder(&["-m", &model, "-tools", "make a hello file"], &[]);
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        assert!(
            run.output.contains("hello.txt is written."),
            "{provider}: {}",
            run.output
        );
        // The agent's own calls, shown as GoshCoder's.
        assert!(run.output.contains("bash"), "{provider}: {}", run.output);
        assert!(!run.output.contains("error:"), "{provider}: {}", run.output);
    }
}

#[test]
fn a_step_that_needs_permission_is_declined_when_nobody_is_there_to_give_it() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        let run = goshcoder(
            &["-m", &model, "-tools", "please approve: make a hello file"],
            &[],
        );
        // Asked, answered no, and the agent told so: nothing waits and
        // nothing is written.
        assert_eq!(run.file("hello.txt"), None, "{provider}: {}", run.output);
        assert!(
            run.output.contains("nobody is here to give one"),
            "{provider}: {}",
            run.output
        );
        assert!(
            run.output.contains("did not write the file"),
            "{provider}: {}",
            run.output
        );
    }
}

#[test]
fn without_tools_an_agent_is_consulted_and_changes_nothing() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        let run = goshcoder(
            &["-m", &model, "is it fine to strip hyphens from slugs?"],
            &[],
        );
        assert!(
            run.output.contains("Recommendation status: revise"),
            "{provider}: {}",
            run.output
        );
        assert_eq!(run.file("hello.txt"), None, "{provider}: {}", run.output);
    }
}

#[test]
fn an_agent_that_is_not_signed_in_or_out_of_allowance_says_what_to_do() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, program) in AGENTS {
        let model = format!("{provider}/default");
        let run = goshcoder(
            &["-m", &model, "-tools", "signed out please"],
            &[("FAKE_CODEX_ACCOUNT", "none")],
        );
        assert!(
            run.output.contains("is not signed in") && run.output.contains(program),
            "{provider}: {}",
            run.output
        );
        let run = goshcoder(&["-m", &model, "-tools", "quota please"], &[]);
        assert!(
            run.output
                .contains("does not switch to another account or to pay-as-you-go"),
            "{provider}: {}",
            run.output
        );
    }
}

#[test]
fn with_yolo_an_agent_runs_the_step_it_would_have_asked_about() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        for flag in ["-yolo", "-agent-permissions=full"] {
            let run = goshcoder(
                &[
                    "-m",
                    &model,
                    "-tools",
                    flag,
                    "please approve: make a hello file",
                ],
                &[],
            );
            assert_eq!(
                run.file("hello.txt").as_deref(),
                Some("hello\n"),
                "{provider} {flag}: {}",
                run.output
            );
            // It is said, in the reply, that nothing is being asked.
            assert!(
                run.output.contains("is running with full permissions"),
                "{provider} {flag}: {}",
                run.output
            );
        }
        // A consultation never gets it: without tools the agent only reads.
        let run = goshcoder(
            &["-m", &model, "-yolo", "please approve: make a hello file"],
            &[],
        );
        assert_eq!(run.file("hello.txt"), None, "{provider}: {}", run.output);
    }
    // Muse Code on a host that will not give its Unrestricted profile runs
    // with approvals off instead, and says which the user got.
    let run = goshcoder(
        &[
            "-m",
            "muse-code/default",
            "-tools",
            "-yolo",
            "please approve: make a hello file",
        ],
        &[("FAKE_MUSE_NO_PROFILES", "1")],
    );
    assert_eq!(
        run.file("hello.txt").as_deref(),
        Some("hello\n"),
        "{}",
        run.output
    );
    assert!(run.output.contains("sandbox still on"), "{}", run.output);
}

#[test]
fn a_plan_is_made_read_only_reviewed_and_then_carried_out() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        // The reviewer first asks for a change, then approves.
        let run = goshcoder_reviewing(
            &["-planner", "-m", &model, "-tools", "add a greeting file"],
            &[],
            &[("deny", "say why a greeting is wanted"), ("approve", "")],
        );
        // The plan is the agent's reply, filed for review.
        let plan = run.file("PLAN.md").unwrap_or_default();
        assert!(
            plan.starts_with("# Greeting file"),
            "{provider}: {}",
            run.output
        );
        assert!(plan.contains("- [ ] Write hello.txt"), "{provider}: {plan}");
        // Nothing was changed until the plan was approved, and then the
        // work was done.
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        assert!(
            run.output.contains("hello.txt is written."),
            "{provider}: {}",
            run.output
        );
        assert_eq!(
            run.output.matches("is up for your review").count(),
            2,
            "{provider}: {}",
            run.output
        );
    }
}

/// What the stand-in for `provider` recorded of a run, one JSON value a
/// line.
fn recorded(log: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The model and the thinking level chosen in GoshCoder are the agent's for
/// the run, said to each agent in the way it takes them. A model name the
/// catalog does not list is passed on as it stands: the agent knows its own.
#[test]
fn the_model_and_thinking_level_asked_for_are_the_agents() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    for (provider, model, variable) in [
        ("muse-code", "muse-ember-1.1", "FAKE_MUSE_LOG"),
        ("antigravity", "gemini-3-pro", "FAKE_AGY_LOG"),
        ("codex-cli", "gpt-6-luna", "FAKE_CODEX_LOG"),
        ("claude-code", "opus[1m]", "FAKE_CLAUDE_LOG"),
    ] {
        let log = std::env::temp_dir().join(format!(
            "goshcoder-driven-log-{}-{}.jsonl",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&log);
        let reference = format!("{provider}/{model}");
        let run = goshcoder(
            &[
                "-m",
                &reference,
                "-thinking",
                "high",
                "-tools",
                "make a hello file",
            ],
            &[(variable, log.to_str().expect("a path"))],
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        let lines = recorded(&log);
        let _ = fs::remove_file(&log);
        // What GoshCoder sent under `method`, as the stand-in logged it.
        let sent = |method: &str| {
            lines
                .iter()
                .filter(|line| line["dir"] == "in" && line["msg"]["method"] == method)
                .map(|line| line["msg"]["params"].clone())
                .collect::<Vec<_>>()
        };
        match provider {
            "muse-code" => {
                assert_eq!(sent("session/start")[0]["modelId"], model, "{lines:?}");
                assert_eq!(sent("turn/start")[0]["reasoningEffort"], "high");
            }
            "antigravity" => {
                let set = sent("session/set_config_option");
                let value_of = |id: &str| {
                    set.iter()
                        .find(|option| option["configId"] == id)
                        .map(|option| option["value"].clone())
                };
                assert_eq!(value_of("model"), Some(model.into()), "{lines:?}");
                assert_eq!(value_of("thought_level"), Some("high".into()), "{lines:?}");
            }
            "codex-cli" => {
                assert_eq!(sent("thread/start")[0]["model"], model, "{lines:?}");
                assert_eq!(sent("turn/start")[0]["effort"], "high");
            }
            _ => {
                let arguments = lines
                    .iter()
                    .find(|line| line["kind"] == "args")
                    .and_then(|line| line["value"].as_array().cloned())
                    .expect("its arguments");
                let after = |flag: &str| {
                    arguments
                        .iter()
                        .position(|argument| argument == flag)
                        .and_then(|at| arguments.get(at + 1).cloned())
                };
                assert_eq!(after("--model"), Some(model.into()), "{arguments:?}");
                assert_eq!(after("--effort"), Some("high".into()), "{arguments:?}");
            }
        }
    }
}

#[test]
fn an_agent_that_is_not_installed_is_said_to_be() {
    // No stand-ins on PATH at all.
    let root = std::env::temp_dir().join(format!("goshcoder-driven-none-{}", std::process::id()));
    fs::create_dir_all(root.join("home")).expect("directory");
    for (provider, program) in AGENTS {
        let output = Command::new(env!("CARGO_BIN_EXE_goshcoder"))
            .args([
                "run",
                "-m",
                &format!("{provider}/default"),
                "-tools",
                "hello",
            ])
            .current_dir(&root)
            .env("PATH", "/nonexistent")
            .env("HOME", root.join("home"))
            .env("GOSHCODER_AGENT_DIR", root.join("agent"))
            .env_remove("GOSHCODER_MUSE_BIN")
            .env_remove("GOSHCODER_AGY_BIN")
            .env_remove("GOSHCODER_CODEX_BIN")
            .env_remove("GOSHCODER_CLAUDE_BIN")
            .env_remove("LOCALAPPDATA")
            .stdin(Stdio::null())
            .output()
            .expect("goshcoder runs");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{provider}: {said}");
        assert!(said.contains(program), "{provider}: {said}");
    }
    let _ = fs::remove_dir_all(root);
}
