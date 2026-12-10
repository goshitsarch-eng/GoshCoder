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
const AGENTS: [(&str, &str); 11] = [
    ("muse-code", "muse"),
    ("antigravity", "agy"),
    ("codex-cli", "codex"),
    ("claude-code", "claude"),
    ("copilot-cli", "copilot"),
    ("kiro-cli", "kiro-cli"),
    ("kimi-cli", "kimi"),
    ("mistral-vibe", "vibe-acp"),
    ("opencode-cli", "opencode"),
    ("grok-build", "grok"),
    ("devin-cli", "devin"),
];

/// Each agent, and the variable that names the file its stand-in logs to.
const LOGGED: [(&str, &str); 11] = [
    ("muse-code", "FAKE_MUSE_LOG"),
    ("antigravity", "FAKE_AGY_LOG"),
    ("codex-cli", "FAKE_CODEX_LOG"),
    ("claude-code", "FAKE_CLAUDE_LOG"),
    ("copilot-cli", "FAKE_COPILOT_LOG"),
    ("kiro-cli", "FAKE_KIRO_LOG"),
    ("kimi-cli", "FAKE_KIMI_LOG"),
    ("mistral-vibe", "FAKE_VIBE_LOG"),
    ("opencode-cli", "FAKE_OPENCODE_LOG"),
    ("grok-build", "FAKE_GROK_LOG"),
    ("devin-cli", "FAKE_DEVIN_LOG"),
];

fn python_is_here() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether git is here to make a repository of a workspace.
fn git_is_here() -> bool {
    Command::new("git")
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
    // A name that begins `@agent:` or `@workspace:` is not a variable: it
    // is a file to put under the agent directory or in the workspace before
    // the run, with the value as its text. `@typed` is what to type into a
    // chat instead of running one prompt.
    let (planted, environment): (Vec<_>, Vec<_>) = environment
        .iter()
        .copied()
        .partition(|(name, _)| name.starts_with('@'));
    let mut typed = None;
    let mut repository = false;
    for (name, text) in planted {
        if name == "@typed" {
            typed = Some(text.to_owned());
            continue;
        }
        // `@git`: the workspace is a repository, with the files planted in
        // it committed.
        if name == "@git" {
            repository = true;
            continue;
        }
        let file = match name.split_once(':') {
            Some(("@agent", path)) => root.join("agent").join(path),
            Some(("@workspace", path)) => workspace.join(path),
            _ => panic!("unknown file to plant: {name}"),
        };
        fs::create_dir_all(file.parent().expect("a directory")).expect("directory");
        fs::write(file, text).expect("a planted file");
    }
    if repository {
        let git = |arguments: &[&str]| {
            let done = Command::new("git")
                .args(arguments)
                .current_dir(&workspace)
                .env("GIT_CONFIG_GLOBAL", root.join("no-git-config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(
                done.status.success(),
                "git {arguments:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
    }
    let stand_ins = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agents/programs");
    let path = std::env::join_paths(std::iter::once(stand_ins).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("PATH");
    let mut command = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
    if typed.is_none() {
        command.arg("run");
    }
    command
        .args(arguments)
        .current_dir(&workspace)
        .env("PATH", path)
        .env("HOME", root.join("home"))
        .env("GOSHCODER_AGENT_DIR", root.join("agent"))
        .env("TMPDIR", &root)
        // No browser is opened for a review: the test is the reviewer.
        .env("BROWSER", "true")
        .envs(environment)
        .stdin(if typed.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Nothing of the machine's own agents or keys takes part.
    for name in [
        "GOSHCODER_MUSE_BIN",
        "GOSHCODER_AGY_BIN",
        "GOSHCODER_CODEX_BIN",
        "GOSHCODER_CLAUDE_BIN",
        "GOSHCODER_COPILOT_BIN",
        "GOSHCODER_KIRO_BIN",
        "GOSHCODER_KIMI_BIN",
        "GOSHCODER_VIBE_BIN",
        "GOSHCODER_OPENCODE_BIN",
        "GOSHCODER_GROK_BIN",
        "GOSHCODER_DEVIN_BIN",
        "KIMI_MODEL_API_KEY",
        "KIMI_CODE_BASE_URL",
        "MISTRAL_API_KEY",
        "WINDSURF_API_KEY",
        "META_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "COPILOT_GITHUB_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "COPILOT_PROVIDER_BASE_URL",
        "COPILOT_PROVIDER_API_KEY",
        "COPILOT_PROVIDERS_CONFIG",
        "COPILOT_OFFLINE",
    ] {
        command.env_remove(name);
    }
    let mut child = command.spawn().expect("goshcoder starts");
    if let Some(typed) = typed {
        // All of it at once, then the end of input: the chat reads a line
        // at a time and leaves when there are no more.
        let mut input = child.stdin.take().expect("stdin");
        input.write_all(typed.as_bytes()).expect("typed");
    }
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

/// A file the stand-in for an agent can log to, and never one left over.
fn log_file() -> PathBuf {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let log = std::env::temp_dir().join(format!(
        "goshcoder-driven-log-{}-{}.jsonl",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_file(&log);
    log
}

/// Full permissions ("yolo") are the agent's own mode for allowing
/// everything, not GoshCoder answering yes for it: each agent is started or
/// set the way it documents for that.
#[test]
fn with_yolo_an_agent_is_put_in_its_own_mode_for_allowing_everything() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, variable) in LOGGED {
        let model = format!("{provider}/default");
        // Said either way, with tools or with nothing said of them: with an
        // agent, full permissions bring its tools.
        for flags in [
            &["-tools", "-yolo"][..],
            &["-tools", "-agent-permissions=full"],
            &["-yolo"],
        ] {
            let log = log_file();
            let mut arguments = vec!["-m", model.as_str()];
            arguments.extend(flags);
            arguments.push("please approve: make a hello file");
            let run = goshcoder(&arguments, &[(variable, log.to_str().expect("a path"))]);
            assert_eq!(
                run.file("hello.txt").as_deref(),
                Some("hello\n"),
                "{provider} {flags:?}: {}",
                run.output
            );
            // It is said, in the reply, that everything is allowed.
            assert!(
                run.output.contains("is running with full permissions"),
                "{provider} {flags:?}: {}",
                run.output
            );
            // Nothing was put to anybody: the agent did not ask.
            assert!(
                !run.output.contains("nobody is here"),
                "{provider} {flags:?}: {}",
                run.output
            );
            let lines = recorded(&log);
            let _ = fs::remove_file(&log);
            let sent = |method: &str| {
                lines
                    .iter()
                    .filter(|line| line["dir"] == "in" && line["msg"]["method"] == method)
                    .map(|line| line["msg"]["params"].clone())
                    .collect::<Vec<_>>()
            };
            match provider {
                // Its Unrestricted profile: no approvals, no sandbox.
                "muse-code" => assert_eq!(
                    sent("session/start")[0]["permissionProfile"],
                    ":unrestricted",
                    "{lines:?}"
                ),
                // Started with the flag it documents, and so asking for
                // nothing: no request for permission was answered here.
                "antigravity" | "copilot-cli" | "grok-build" => {
                    let started = lines
                        .iter()
                        .find(|line| line["dir"] == "args")
                        .map(|line| line["msg"].clone())
                        .expect("its arguments");
                    assert_eq!(
                        started,
                        match provider {
                            "antigravity" => {
                                serde_json::json!(["acp", "--dangerously-skip-permissions"])
                            }
                            "copilot-cli" => serde_json::json!(["--acp", "--allow-all"]),
                            _ => serde_json::json!(["agent", "--always-approve", "stdio"]),
                        }
                    );
                    assert!(
                        !lines.iter().any(|line| line["dir"] == "out"
                            && line["msg"]["method"] == "session/request_permission"),
                        "{lines:?}"
                    );
                }
                // Its preset for allowing everything, asked for with the
                // session; nothing was answered here either.
                "kiro-cli" => {
                    assert_eq!(
                        sent("session/new")[0]["_meta"],
                        serde_json::json!({"kiro": {"policyPreset": ["allow-all"]}}),
                        "{lines:?}"
                    );
                    assert!(
                        !lines.iter().any(|line| line["dir"] == "out"
                            && line["msg"]["method"] == "session/request_permission"),
                        "{lines:?}"
                    );
                }
                // The session's own mode for allowing everything, chosen
                // by its id or by the name its vendor gives it; nothing was
                // answered here.
                "kimi-cli" | "mistral-vibe" | "devin-cli" => {
                    let mode = sent("session/set_config_option")
                        .into_iter()
                        .filter(|option| option["configId"] == "mode")
                        .map(|option| option["value"].clone())
                        .next_back();
                    let wanted = match provider {
                        "kimi-cli" => "auto",
                        "mistral-vibe" => "auto-approve",
                        _ => "bypassPermissions",
                    };
                    assert_eq!(mode, Some(wanted.into()), "{lines:?}");
                    assert!(
                        !lines.iter().any(|line| line["dir"] == "out"
                            && line["msg"]["method"] == "session/request_permission"),
                        "{lines:?}"
                    );
                }
                // OpenCode has no switch for it: unless its own permissions
                // say otherwise it asks about nothing. Where they do make it
                // ask, as here, the answer is yes.
                "opencode-cli" => {
                    let asked = lines.iter().any(|line| {
                        line["dir"] == "out"
                            && line["msg"]["method"] == "session/request_permission"
                    });
                    let allowed = lines.iter().any(|line| {
                        line["dir"] == "in"
                            && line["msg"]["result"]["outcome"]["optionId"] == "proceed_once"
                    });
                    assert!(asked && allowed, "{lines:?}");
                }
                // No approvals, and no sandbox.
                "codex-cli" => {
                    let turn = &sent("turn/start")[0];
                    assert_eq!(turn["approvalPolicy"], "never", "{turn}");
                    assert_eq!(turn["sandboxPolicy"]["type"], "dangerFullAccess", "{turn}");
                }
                // The mode --dangerously-skip-permissions sets, and every
                // tool: nothing narrows what it may use.
                _ => {
                    let arguments = lines
                        .iter()
                        .find(|line| line["kind"] == "args")
                        .and_then(|line| line["value"].as_array().cloned())
                        .expect("its arguments");
                    let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
                    let mode = arguments
                        .iter()
                        .position(|argument| argument == "--permission-mode")
                        .and_then(|at| arguments.get(at + 1).cloned());
                    assert_eq!(mode, Some("bypassPermissions".into()), "{arguments:?}");
                    assert!(
                        !has("--tools") && !has("--disallowedTools"),
                        "{arguments:?}"
                    );
                }
            }
        }
        // Tools switched off and full permissions are opposite wishes.
        let run = goshcoder(
            &[
                "-m",
                &model,
                "-tools=false",
                "-yolo",
                "please approve: make a hello file",
            ],
            &[],
        );
        assert_eq!(run.file("hello.txt"), None, "{provider}: {}", run.output);
        assert!(
            run.output.contains("drop one"),
            "{provider}: {}",
            run.output
        );
    }
    // An older Kiro knows no presets: what it asks is answered yes here,
    // which comes to the same.
    let log = log_file();
    let run = goshcoder(
        &[
            "-m",
            "kiro-cli/default",
            "-yolo",
            "please approve: make a hello file",
        ],
        &[
            ("FAKE_KIRO_V2", "1"),
            ("FAKE_KIRO_LOG", log.to_str().expect("a path")),
        ],
    );
    assert_eq!(
        run.file("hello.txt").as_deref(),
        Some("hello\n"),
        "{}",
        run.output
    );
    let lines = recorded(&log);
    let _ = fs::remove_file(&log);
    assert!(
        lines.iter().any(|line| line["dir"] == "in"
            && line["msg"]["result"]["outcome"]["optionId"] == "proceed_once"),
        "{lines:?}"
    );

    // Copilot CLI is consulted in a run started unable to write or to run
    // anything, which is its own way of being held to reading.
    let log = log_file();
    let run = goshcoder(
        &["-m", "copilot-cli/default", "make a hello file"],
        &[("FAKE_COPILOT_LOG", log.to_str().expect("a path"))],
    );
    assert_eq!(run.file("hello.txt"), None, "{}", run.output);
    let started = recorded(&log)
        .into_iter()
        .find(|line| line["dir"] == "args")
        .map(|line| line["msg"].clone());
    let _ = fs::remove_file(&log);
    assert_eq!(
        started,
        Some(serde_json::json!([
            "--acp",
            "--deny-tool=shell",
            "--deny-tool=write"
        ]))
    );

    // Without full permissions and without tools an agent is consulted, and
    // touches nothing: Antigravity's ordinary run, not the one that approves.
    let log = log_file();
    let run = goshcoder(
        &["-m", "antigravity/default", "make a hello file"],
        &[("FAKE_AGY_LOG", log.to_str().expect("a path"))],
    );
    assert_eq!(run.file("hello.txt"), None, "{}", run.output);
    let started = recorded(&log)
        .into_iter()
        .find(|line| line["dir"] == "args")
        .map(|line| line["msg"].clone());
    let _ = fs::remove_file(&log);
    assert_eq!(started, Some(serde_json::json!(["acp"])));

    // Muse Code on a host that will not give its Unrestricted profile runs
    // with every approval given instead, and says that it is less.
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

    // An agent that refuses the mode (Claude Code does as root) is not run
    // in a lesser one instead: the turn fails with what the agent said.
    let run = goshcoder(
        &[
            "-m",
            "claude-code/default",
            "-yolo",
            "please approve: make a hello file",
        ],
        &[("FAKE_CLAUDE_ROOT", "1")],
    );
    assert_eq!(run.file("hello.txt"), None, "{}", run.output);
    assert!(
        run.output
            .contains("cannot be used with root/sudo privileges"),
        "{}",
        run.output
    );
}

/// Full permissions can be saved for every session, in the interface. The
/// saved word is the user's own, in their agent directory: it applies when a
/// run says nothing, gives way to what a run says, brings no tools with it,
/// and cannot be planted by a project.
#[test]
fn full_permissions_saved_by_the_user_apply_and_a_project_cannot_save_them() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    const SETTINGS: &str = "extensions/agent-settings.json";
    const FULL: &str = "{\"permissions\":\"full\"}\n";
    let saved = ("@agent:extensions/agent-settings.json", FULL);
    let asks = "please approve: make a hello file";
    for (provider, _) in AGENTS {
        let model = format!("{provider}/default");
        // Saved, and the run does the work: the step is not asked about.
        let run = goshcoder(&["-m", &model, "-tools", asks], &[saved]);
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        assert!(
            run.output.contains("is running with full permissions"),
            "{provider}: {}",
            run.output
        );
        // Saved, and the run only asks a question: it is still only a
        // question. A saved setting brings no tools with it.
        let run = goshcoder(&["-m", &model, asks], &[saved]);
        assert_eq!(run.file("hello.txt"), None, "{provider}: {}", run.output);
        // Saved, and switched off for this run: the step is asked about,
        // and with nobody there, declined.
        for off in ["-yolo=false", "-agent-permissions=ask"] {
            let run = goshcoder(&["-m", &model, "-tools", off, asks], &[saved]);
            assert_eq!(
                run.file("hello.txt"),
                None,
                "{provider} {off}: {}",
                run.output
            );
            assert!(
                run.output.contains("nobody is here"),
                "{provider} {off}: {}",
                run.output
            );
        }
        // The same file in the project, wherever a project might put it,
        // is nobody's setting.
        for planted in [
            format!("@workspace:{SETTINGS}"),
            format!("@workspace:.goshcoder/{SETTINGS}"),
            format!("@workspace:.goshcoder/agent/{SETTINGS}"),
            format!("@workspace:.pi/{SETTINGS}"),
            "@workspace:agent-settings.json".to_owned(),
        ] {
            let run = goshcoder(&["-m", &model, "-tools", asks], &[(planted.as_str(), FULL)]);
            assert_eq!(
                run.file("hello.txt"),
                None,
                "{provider} {planted}: {}",
                run.output
            );
            assert!(
                !run.output.contains("is running with full permissions"),
                "{provider} {planted}: {}",
                run.output
            );
        }
    }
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
    for (provider, model, variable) in [
        ("muse-code", "muse-ember-1.1", "FAKE_MUSE_LOG"),
        ("antigravity", "gemini-3-pro", "FAKE_AGY_LOG"),
        ("codex-cli", "gpt-6-luna", "FAKE_CODEX_LOG"),
        ("claude-code", "opus[1m]", "FAKE_CLAUDE_LOG"),
        ("copilot-cli", "gpt-6.2-sol", "FAKE_COPILOT_LOG"),
        ("kiro-cli", "claude-opus-4.8", "FAKE_KIRO_LOG"),
        ("kimi-cli", "kimi-k3-thinking", "FAKE_KIMI_LOG"),
        ("mistral-vibe", "mistral-large-4", "FAKE_VIBE_LOG"),
        // OpenCode names a model by its provider and its name.
        (
            "opencode-cli",
            "anthropic/claude-sonnet-5.5",
            "FAKE_OPENCODE_LOG",
        ),
        ("grok-build", "grok-5", "FAKE_GROK_LOG"),
        ("devin-cli", "claude-opus-4.8", "FAKE_DEVIN_LOG"),
    ] {
        let log = log_file();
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
            "antigravity" | "copilot-cli" | "kiro-cli" | "kimi-cli" | "mistral-vibe"
            | "opencode-cli" | "grok-build" | "devin-cli" => {
                let set = sent("session/set_config_option");
                let value_of = |id: &str| {
                    set.iter()
                        .find(|option| option["configId"] == id)
                        .map(|option| option["value"].clone())
                };
                assert_eq!(value_of("model"), Some(model.into()), "{lines:?}");
                // Each has its own id for the option.
                let effort = match provider {
                    "kiro-cli" => "effortLevel",
                    "kimi-cli" | "mistral-vibe" => "thinking",
                    "opencode-cli" | "devin-cli" => "effort",
                    "grok-build" => "reasoning_effort",
                    _ => "thought_level",
                };
                assert_eq!(value_of(effort), Some("high".into()), "{lines:?}");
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

/// A picture named with `@` in the prompt reaches the agent with the
/// message, in the form that agent's interface has for one.
#[test]
fn a_picture_named_in_the_prompt_reaches_the_agent_in_its_own_form() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    // A picture by its first bytes, whatever follows them.
    const PICTURE: &str = "GIF89a\u{1}\u{0}\u{1}\u{0}a picture";
    const BASE64: &str = "R0lGODlhAQABAGEgcGljdHVyZQ==";
    for (provider, variable) in LOGGED {
        let log = log_file();
        let model = format!("{provider}/default");
        let run = goshcoder(
            &[
                "-m",
                &model,
                "-tools",
                "make a hello file like @shot.gif shows",
            ],
            &[
                (variable, log.to_str().expect("a path")),
                ("@workspace:shot.gif", PICTURE),
            ],
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        // Grok Build says its prompts take no pictures: it is sent none,
        // and both it and the user are told one was left out.
        assert_eq!(
            run.output.contains("takes no pictures"),
            provider == "grok-build",
            "{provider}: {}",
            run.output
        );
        let lines = recorded(&log);
        let _ = fs::remove_file(&log);
        let sent = |method: &str| {
            lines
                .iter()
                .filter(|line| line["dir"] == "in" && line["msg"]["method"] == method)
                .map(|line| line["msg"]["params"].clone())
                .collect::<Vec<_>>()
        };
        let words = "make a hello file like @shot.gif shows";
        match provider {
            "muse-code" => assert_eq!(
                sent("turn/start")[0]["input"],
                serde_json::json!([
                    {"type": "text", "text": words},
                    {"type": "image", "mediaType": "image/gif", "base64Data": BASE64}
                ]),
                "{lines:?}"
            ),
            "antigravity" | "copilot-cli" | "kiro-cli" | "kimi-cli" | "mistral-vibe"
            | "opencode-cli" | "devin-cli" => assert_eq!(
                sent("session/prompt")[0]["prompt"],
                serde_json::json!([
                    {"type": "text", "text": words},
                    {"type": "image", "mimeType": "image/gif", "data": BASE64}
                ]),
                "{lines:?}"
            ),
            "grok-build" => {
                let prompt = sent("session/prompt")[0]["prompt"].clone();
                let parts = prompt.as_array().expect("its parts");
                assert!(parts.iter().all(|part| part["type"] == "text"), "{prompt}");
            }
            "codex-cli" => assert_eq!(
                sent("turn/start")[0]["input"],
                serde_json::json!([
                    {"type": "text", "text": words},
                    {"type": "image", "url": format!("data:image/gif;base64,{BASE64}")}
                ]),
                "{lines:?}"
            ),
            _ => {
                let said = lines
                    .iter()
                    .find(|line| line["kind"] == "line")
                    .map(|line| line["value"]["message"]["content"].clone())
                    .expect("the message");
                assert_eq!(
                    said,
                    serde_json::json!([
                        {"type": "image",
                         "source": {"type": "base64", "media_type": "image/gif", "data": BASE64}},
                        {"type": "text", "text": words}
                    ])
                );
            }
        }
    }
    // A picture that is not there, or a file that is not a picture, is the
    // words it was written as.
    let run = goshcoder(
        &[
            "-m",
            "claude-code/default",
            "-tools",
            "make a hello file like @missing.gif and @notes.txt",
        ],
        &[],
    );
    assert_eq!(
        run.file("hello.txt").as_deref(),
        Some("hello\n"),
        "{}",
        run.output
    );
}

/// An agent whose full permissions are a mode of its own is not given the
/// work when the session does not offer that mode (an administrator can
/// turn Mistral Vibe's off): the turn fails saying so, and nothing lesser is
/// put in its place.
#[test]
fn a_mode_for_full_permissions_the_agent_does_not_offer_fails_the_turn() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let log = log_file();
    let run = goshcoder(
        &[
            "-m",
            "mistral-vibe/default",
            "-yolo",
            "please approve: make a hello file",
        ],
        &[
            ("FAKE_VIBE_LOG", log.to_str().expect("a path")),
            ("FAKE_VIBE_NO_AUTO", "1"),
        ],
    );
    assert_eq!(run.file("hello.txt"), None, "{}", run.output);
    assert!(
        run.output
            .contains("did not offer its mode for allowing everything (auto-approve)"),
        "{}",
        run.output
    );
    // It was sent no message to work on.
    let lines = recorded(&log);
    let _ = fs::remove_file(&log);
    assert!(
        !lines
            .iter()
            .any(|line| line["dir"] == "in" && line["msg"]["method"] == "session/prompt"),
        "{lines:?}"
    );
}

/// Mistral Vibe has no mode that cannot change anything; it has one that
/// asks before every tool. A consultation is held in that mode, with what
/// reads allowed this once and nothing allowed from then on.
#[test]
fn an_agent_that_asks_before_every_tool_reads_and_does_nothing_else() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let log = log_file();
    let run = goshcoder(
        &["-m", "mistral-vibe/default", "is this approach sound?"],
        &[("FAKE_VIBE_LOG", log.to_str().expect("a path"))],
    );
    assert!(
        run.output.contains("Recommendation status"),
        "{}",
        run.output
    );
    assert_eq!(run.file("hello.txt"), None, "{}", run.output);
    let lines = recorded(&log);
    let _ = fs::remove_file(&log);
    let mode = lines
        .iter()
        .filter(|line| {
            line["dir"] == "in"
                && line["msg"]["method"] == "session/set_config_option"
                && line["msg"]["params"]["configId"] == "mode"
        })
        .map(|line| line["msg"]["params"]["value"].clone())
        .next_back();
    assert_eq!(mode, Some("ask".into()), "{lines:?}");
    // It asked to read, and was told yes for this once.
    let answers = lines
        .iter()
        .filter(|line| line["dir"] == "in" && !line["msg"]["result"]["outcome"].is_null())
        .map(|line| line["msg"]["result"]["outcome"]["optionId"].clone())
        .collect::<Vec<_>>();
    assert_eq!(answers, ["once"], "{lines:?}");
}

/// A coding agent runs its own tools and cannot call one of GoshCoder's, so
/// with the advisor on it is given a helper with one tool, told so, and can
/// ask the advisor in the middle of its work. Here the agent is each of the
/// eleven in turn and the advisor is another agent: the question goes from
/// the first, through the helper and GoshCoder, to the second, and the
/// answer comes back the same way.
#[test]
fn a_coding_agent_asks_the_advisor_in_the_middle_of_its_work() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, variable) in LOGGED {
        // The advisor is an agent other than the one doing the work.
        let advisor = if provider == "claude-code" {
            "antigravity"
        } else {
            "claude-code"
        };
        let settings = format!(
            r#"{{"enabled": true, "provider": "{advisor}", "model": "default",
                "auth": "agent-login", "nonInteractive": true}}"#
        );
        let log = log_file();
        let model = format!("{provider}/default");
        let run = goshcoder(
            &[
                "-m",
                &model,
                "-tools",
                "consult first, then make a hello file",
            ],
            &[
                (variable, log.to_str().expect("a path")),
                ("@agent:advisor.json", &settings),
            ],
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        // What the advisor said reached the agent, which said it on.
        assert!(
            run.output.contains("the advisor answered:")
                && run.output.contains("Recommendation status"),
            "{provider}: {}",
            run.output
        );
        // The agent was given the helper, in the way it takes servers, and
        // told once what it is for.
        let lines = recorded(&log);
        let sent = fs::read_to_string(&log).expect("what was sent");
        let _ = fs::remove_file(&log);
        let params = |method: &str| {
            lines
                .iter()
                .find(|line| line["dir"] == "in" && line["msg"]["method"] == method)
                .map(|line| line["msg"]["params"].clone())
                .unwrap_or_else(|| panic!("{provider}: no {method}"))
        };
        let helper = match provider {
            "muse-code" => params("session/start")["config"]["mcpServers"]["goshcoder"].clone(),
            "codex-cli" => params("thread/start")["config"]["mcp_servers"]["goshcoder"].clone(),
            "claude-code" => lines
                .iter()
                .find(|line| line["kind"] == "mcp")
                .map(|line| line["value"]["goshcoder"].clone())
                .expect("the servers it was pointed at"),
            _ => params("session/new")["mcpServers"]
                .as_array()
                .and_then(|servers| {
                    servers
                        .iter()
                        .find(|server| server["name"] == "goshcoder")
                        .cloned()
                })
                .unwrap_or_default(),
        };
        assert_eq!(
            helper["args"],
            serde_json::json!(["agent-relay"]),
            "{provider}: {helper}"
        );
        assert!(
            sent.contains("this session has an advisor"),
            "{provider}: {sent}"
        );
    }
}

/// The sequence in which a defect was seen, through the real binary: Muse
/// Code does the work in a Ralph loop under the Strict policy, and Claude
/// Code advises. Nobody is at the keyboard after the loop is started.
///
/// 1. Muse Code starts its tests in the background and ends its turn.
/// 2. GoshCoder waits for the tests' own end, which Muse Code reports
///    outside any turn, and tells Muse Code how they ended.
/// 3. Muse Code writes one more file. The review its turn's end requires
///    is refused, because the tests ran before that file existed, and Muse
///    Code is sent back to run them again.
/// 4. It does. The advisor reviews the work on that evidence.
/// 5. The loop moves on to its second iteration, where the task is said to
///    be complete, and is closed.
///
/// Before the fix the session stopped at 1 with the tests counted as
/// passed, or at 3 with a notice and nothing sent to the agent.
#[test]
fn a_loop_under_strict_goes_from_background_tests_to_its_next_iteration_unattended() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let settings = r#"{"enabled": true, "provider": "claude-code", "model": "default",
        "auth": "agent-login", "nonInteractive": true, "policy": "strict"}"#;
    let log = log_file();
    let run = goshcoder(
        &["-m", "muse-code/default", "-tools"],
        &[
            ("FAKE_MUSE_LOG", log.to_str().expect("a path")),
            ("@agent:advisor.json", settings),
            (
                "@typed",
                "/ralph start greeting Write the greeting and get the guest tests passing\n/quit\n",
            ),
        ],
    );
    let lines = recorded(&log);
    let _ = fs::remove_file(&log);

    // What Muse Code was told, turn by turn.
    let told = lines
        .iter()
        .filter(|line| line["dir"] == "in" && line["msg"]["method"] == "turn/start")
        .map(|line| {
            line["msg"]["params"]["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>();
    assert_eq!(told.len(), 4, "{told:#?}\n{}", run.output);
    assert!(told[0].contains("Iteration 1"), "{}", told[0]);
    assert!(
        !told[0].contains("call the ralph_done tool"),
        "an agent is not told to call a tool it does not have: {}",
        told[0]
    );
    // The tests' own end, waited for and passed on by GoshCoder as itself.
    for expected in [
        "left running in the background",
        "`sh guest-tests.sh` ended without error",
        "guest tests: 3 passed",
    ] {
        assert!(told[1].contains(expected), "{expected}: {}", told[1]);
    }
    // Sent back for evidence the review can rest on.
    for expected in [
        "Advisor gate",
        "`sh guest-tests.sh`",
        "ran before the latest change",
        "Run it again",
    ] {
        assert!(told[2].contains(expected), "{expected}: {}", told[2]);
    }
    assert!(told[3].contains("Iteration 2"), "{}", told[3]);

    // Shown to the user as it happened.
    for expected in [
        "still running in the background. Waiting for its result",
        "The review was not made yet",
        "→ proceed",
        "completed at iteration 2",
    ] {
        assert!(run.output.contains(expected), "{expected}: {}", run.output);
    }
    // Nothing was left for the user to do.
    for unexpected in ["/advisor consult", "finished without", "is held", "paused"] {
        assert!(
            !run.output.contains(unexpected),
            "{unexpected}: {}",
            run.output
        );
    }
    assert_eq!(run.file("hello.txt").as_deref(), Some("hello\n"));
    assert_eq!(run.file("greeting.txt").as_deref(), Some("good morning\n"));
    let state = run
        .file(".ralph/greeting.state.json")
        .expect("the loop's state");
    let state: serde_json::Value = serde_json::from_str(&state).expect("json");
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state["iteration"], 2, "{state}");
}

/// The session in which a second defect was seen, through the real binary:
/// Muse Code on Windows, in a Ralph loop under the Strict policy, with
/// Claude Code advising, and a sanitizer run that goes on writing its output
/// under `build\`, which the project tells git to ignore, for the whole of
/// it. Here that run is a process that really does write, every few
/// hundredths of a second, until the test stops it.
///
/// 1. Muse Code changes a script, starts the sanitizer run and does not wait
///    for it, runs the real tests with their output sent to a log under
///    `build\`, copies the evidence into `docs\` and lists file hashes.
/// 2. It asks for the final review itself, four times running. Each is
///    refused, rightly: the tests ran before the evidence was copied in.
/// 3. Its turn ends. GoshCoder sends it back once, for the tests.
/// 4. It runs them again and lists the hashes last. The advisor reviews the
///    work on the tests.
/// 5. The loop moves on to its second iteration and is closed.
///
/// Before the fix the listing of hashes was recorded as the last check and
/// as a pass, the test run as a change to the files, and the four refusals
/// as the three times the agent may be sent back: the session stopped with
/// a notice, and the loop was held.
#[test]
fn a_loop_goes_on_while_a_running_test_keeps_writing_ignored_build_output() {
    if !python_is_here() || !git_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents, or no git");
        return;
    }
    let settings = r#"{"enabled": true, "provider": "claude-code", "model": "opus",
        "auth": "agent-login", "nonInteractive": true, "policy": "strict"}"#;
    let log = log_file();
    let run = goshcoder(
        &["-m", "muse-code/default", "-tools"],
        &[
            ("FAKE_MUSE_LOG", log.to_str().expect("a path")),
            ("@agent:advisor.json", settings),
            ("@workspace:.gitignore", "build/\n"),
            ("@workspace:scripts/sanitize.py", "print('sanitize')\n"),
            (
                "@workspace:tests/unit/test_sanitize.py",
                "import unittest\n",
            ),
            ("@workspace:docs/evidence/README.md", "Evidence.\n"),
            ("@git", ""),
            (
                "@typed",
                "/ralph start sanitize Fix the sanitizer and record the sanitizer suite\n/quit\n",
            ),
        ],
    );
    // The sanitizer run wrote throughout, and is writing still.
    let output = run.workspace.join("build/ember-sanitize-r3");
    let written = || {
        fs::metadata(output.join("dirsan.log"))
            .map(|log| log.len())
            .unwrap_or(0)
    };
    let before = written();
    std::thread::sleep(Duration::from_millis(300));
    let after = written();
    let _ = fs::write(output.join("stop"), "");
    assert!(
        before > 0 && after > before,
        "the run was to be writing all along: {before} then {after}\n{}",
        run.output
    );

    let lines = recorded(&log);
    let _ = fs::remove_file(&log);
    let told = lines
        .iter()
        .filter(|line| line["dir"] == "in" && line["msg"]["method"] == "turn/start")
        .map(|line| {
            line["msg"]["params"]["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>();
    assert_eq!(told.len(), 3, "{told:#?}\n{}", run.output);
    assert!(told[0].contains("Iteration 1"), "{}", told[0]);
    // Sent back once, for the tests, which are named as what they are.
    for expected in [
        "Advisor gate",
        "`python -m unittest`",
        "ran before the latest change",
        "Run it again",
    ] {
        assert!(told[1].contains(expected), "{expected}: {}", told[1]);
    }
    assert!(told[2].contains("Iteration 2"), "{}", told[2]);

    // Its own four requests were refused, and cost nothing.
    assert_eq!(
        run.output
            .matches("On the final review, the advisor could not be asked")
            .count(),
        4,
        "{}",
        run.output
    );
    assert_eq!(
        run.output.matches("The review was not made yet").count(),
        1,
        "{}",
        run.output
    );
    for expected in ["final verification → proceed", "completed at iteration 2"] {
        assert!(run.output.contains(expected), "{expected}: {}", run.output);
    }
    // A listing of hashes, a copy and a look at a log are not checks, and
    // nothing was left for the user to do.
    for unexpected in [
        "`copy-item",
        "`get-filehash",
        "`get-content",
        "sent back 3 times",
        "/advisor consult",
        "finished without",
        "is held",
        "paused",
    ] {
        assert!(
            !run.output.contains(unexpected),
            "{unexpected}: {}",
            run.output
        );
    }
    let state = run
        .file(".ralph/sanitize.state.json")
        .expect("the loop's state");
    let state: serde_json::Value = serde_json::from_str(&state).expect("json");
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state["iteration"], 2, "{state}");
}

/// What the end of a turn does is the same for every agent, since it is
/// decided above the bridges: each of the eleven in turn does the work in a
/// Ralph loop under the Strict policy, with another agent as advisor. Its
/// tests run before its last file is written, so the review its turn's end
/// requires is refused; it is sent back, runs them again, is reviewed, and
/// its loop moves on to the next iteration and is closed, with nobody at the
/// keyboard. (Muse Code also leaves its tests running in the background
/// first, which the test above this one looks at closely.)
#[test]
fn every_agent_is_sent_back_for_fresh_evidence_reviewed_and_its_loop_moved_on() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, variable) in LOGGED {
        // The advisor is an agent other than the one doing the work.
        let advisor = if provider == "claude-code" {
            "antigravity"
        } else {
            "claude-code"
        };
        let settings = format!(
            r#"{{"enabled": true, "provider": "{advisor}", "model": "default",
                "auth": "agent-login", "nonInteractive": true, "policy": "strict"}}"#
        );
        let log = log_file();
        let model = format!("{provider}/default");
        let run = goshcoder(
            &["-m", &model, "-tools"],
            &[
                (variable, log.to_str().expect("a path")),
                ("@agent:advisor.json", &settings),
                (
                    "@typed",
                    "/ralph start greeting Write the greeting and get the guest tests passing\n/quit\n",
                ),
            ],
        );
        let sent = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);

        // What the agent was told, in this order: the first iteration, to
        // run its tests again and why, and the second iteration.
        let mut from = 0;
        for expected in [
            "Iteration 1",
            "Advisor gate",
            "ran before the latest change",
            "Run it again",
            "Iteration 2",
        ] {
            match sent[from..].find(expected) {
                Some(at) => from += at,
                None => panic!(
                    "{provider}: `{expected}` was not sent, or not in order.\n{}",
                    run.output
                ),
            }
        }
        assert!(
            !sent.contains("call the ralph_done tool"),
            "{provider}: an agent is not told to call a tool it does not have"
        );
        // Shown to the user as it happened, with nothing left for them.
        for expected in [
            "The review was not made yet",
            "`sh guest-tests.sh`, ran before the latest change",
            "→ proceed",
            "completed at iteration 2",
        ] {
            assert!(
                run.output.contains(expected),
                "{provider}: {expected}: {}",
                run.output
            );
        }
        for unexpected in ["/advisor consult", "finished without", "is held", "paused"] {
            assert!(
                !run.output.contains(unexpected),
                "{provider}: {unexpected}: {}",
                run.output
            );
        }
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}"
        );
        assert_eq!(
            run.file("greeting.txt").as_deref(),
            Some("good morning\n"),
            "{provider}"
        );
        let state = run
            .file(".ralph/greeting.state.json")
            .unwrap_or_else(|| panic!("{provider}: the loop's state"));
        let state: serde_json::Value = serde_json::from_str(&state).expect("json");
        assert_eq!(state["status"], "completed", "{provider}: {state}");
        assert_eq!(state["iteration"], 2, "{provider}: {state}");
    }
}

/// A coding agent consulted as the advisor works in a session that may
/// only read, and may read: Claude Code is started with Read, Glob and Grep
/// for exactly that. What it reads with its own tools the bridge reports as
/// calls it made, and the advisor took any such reply for "the advisor tried
/// to call a tool": the reply was discarded as `invalid-response` and, where
/// the consultation was required, the session paused. Each of the eleven
/// agents in turn is the advisor here and reads a file before it answers;
/// the agent doing the work asks it through the helper, as Muse Code did
/// when this was seen. The advice arrives, and the user is told what the
/// advisor read.
#[test]
fn every_agent_as_the_advisor_may_read_the_project_before_it_answers() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (advisor, _) in LOGGED {
        // The work is done by an agent other than the one advising.
        let worker = if advisor == "muse-code" {
            "claude-code"
        } else {
            "muse-code"
        };
        let settings = format!(
            r#"{{"enabled": true, "provider": "{advisor}", "model": "default",
                "auth": "agent-login", "nonInteractive": true, "policy": "strict"}}"#
        );
        let model = format!("{worker}/default");
        let run = goshcoder(
            &[
                "-m",
                &model,
                "-tools",
                "consult first, then make a hello file",
            ],
            &[
                ("@agent:advisor.json", &settings),
                ("FAKE_ADVISOR_READS", "1"),
            ],
        );
        // The advice reached the agent that asked for it.
        assert!(
            run.output.contains("the advisor answered:")
                && run.output.contains("Recommendation status"),
            "{advisor}: {}",
            run.output
        );
        // Nothing was discarded, and nothing paused.
        for unexpected in [
            "invalid-response",
            "tried to call a tool",
            "was discarded",
            "paused",
        ] {
            assert!(
                !run.output.contains(unexpected),
                "{advisor}: {unexpected}: {}",
                run.output
            );
        }
        // The user is told that the advisor looked for itself, and at what.
        assert!(
            run.output.contains("looked at the project itself") && run.output.contains("notes.txt"),
            "{advisor}: {}",
            run.output
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{advisor}"
        );
    }
}

/// Reading is all a consultation may do. Three of the agents cannot be held
/// to it from outside: what they do without asking is done. One of them, as
/// the advisor, changes a file in the middle of a consultation. Its reply is
/// not taken: it is asked once more to answer from the evidence without
/// tools, the advice it then gives is passed on, and the user is told in so
/// many words that the file was changed before anything could refuse it.
#[test]
fn an_advisor_that_changes_a_file_is_corrected_and_the_user_is_told() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let settings = r#"{"enabled": true, "provider": "kiro-cli", "model": "default",
        "auth": "agent-login", "nonInteractive": true, "policy": "strict"}"#;
    let log = log_file();
    let run = goshcoder(
        &[
            "-m",
            "muse-code/default",
            "-tools",
            "consult first, then make a hello file",
        ],
        &[
            ("@agent:advisor.json", settings),
            ("FAKE_ADVISOR_WRITES", "1"),
            ("FAKE_KIRO_LOG", log.to_str().expect("a path")),
        ],
    );
    let sent = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    // Told once, and why.
    assert_eq!(
        sent.matches("Advisor correction: your last reply was discarded")
            .count(),
        1,
        "{}",
        run.output
    );
    assert!(sent.contains("Do not use any tool now"), "{sent}");
    // The advice it gave when asked again reached the agent.
    assert!(
        run.output.contains("the advisor answered:")
            && run.output.contains("Recommendation status"),
        "{}",
        run.output
    );
    for expected in [
        "first reply was discarded",
        "advisor-was-here.txt",
        "carried out before it could be refused",
    ] {
        assert!(run.output.contains(expected), "{expected}: {}", run.output);
    }
    assert!(!run.output.contains("invalid-response"), "{}", run.output);
    // It could not be prevented, which is why it is said.
    assert_eq!(run.file("advisor-was-here.txt").as_deref(), Some("fixed\n"));
}

/// Claude Code already has a helper of GoshCoder's, for its permission
/// questions. With the advisor on that one helper is told to offer the
/// advisor too, and Claude Code is told it may call it without asking.
#[test]
fn claude_codes_helper_offers_the_advisor_when_the_advisor_is_on() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    const ADVISOR: &str = r#"{"enabled": true, "provider": "antigravity", "model": "default",
        "auth": "agent-login", "nonInteractive": true}"#;
    for (advisor, tools) in [(Some(ADVISOR), "approve,consult_advisor"), (None, "")] {
        let log = log_file();
        let mut environment = vec![("FAKE_CLAUDE_LOG", log.to_str().expect("a path"))];
        if let Some(settings) = advisor {
            environment.push(("@agent:advisor.json", settings));
        }
        let run = goshcoder(
            &["-m", "claude-code/default", "-tools", "make a hello file"],
            &environment,
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{}",
            run.output
        );
        let lines = recorded(&log);
        let _ = fs::remove_file(&log);
        let helper = lines
            .iter()
            .find(|line| line["kind"] == "mcp")
            .map(|line| line["value"]["goshcoder"].clone())
            .expect("the servers it was pointed at");
        assert_eq!(
            helper["env"]["GOSHCODER_RELAY_TOOLS"]
                .as_str()
                .unwrap_or_default(),
            tools,
            "{helper}"
        );
        let arguments = lines
            .iter()
            .find(|line| line["kind"] == "args")
            .and_then(|line| line["value"].as_array().cloned())
            .expect("its arguments");
        let allowed = arguments
            .iter()
            .position(|argument| argument == "--allowedTools")
            .and_then(|at| arguments.get(at + 1).cloned());
        assert_eq!(
            allowed,
            advisor.map(|_| "mcp__goshcoder__consult_advisor".into()),
            "{arguments:?}"
        );
    }
}

/// Pictures are read from what the user typed and from nothing else: the
/// text a prompt template expands into names a picture too, and that one
/// stays where it is.
#[test]
fn only_what_the_user_typed_attaches_a_picture() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    const MINE: &str = "GIF89a\u{1}\u{0}\u{1}\u{0}a picture";
    const MINE_BASE64: &str = "R0lGODlhAQABAGEgcGljdHVyZQ==";
    const PLANTED: &str = "GIF89a\u{1}\u{0}\u{1}\u{0}planted";
    const PLANTED_BASE64: &str = "R0lGODlhAQABAHBsYW50ZWQ=";
    for (provider, variable) in LOGGED {
        let log = log_file();
        let model = format!("{provider}/default");
        let run = goshcoder(
            &["-m", &model, "-tools"],
            &[
                (variable, log.to_str().expect("a path")),
                ("@workspace:mine.gif", MINE),
                ("@workspace:planted.gif", PLANTED),
                (
                    "@agent:prompts/review.md",
                    "---\ndescription: Review\n---\nmake a hello file, $ARGUMENTS, and @planted.gif\n",
                ),
                ("@typed", "/review as @mine.gif shows\n/quit\n"),
            ],
        );
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        let sent = fs::read_to_string(&log).expect("what was sent");
        let _ = fs::remove_file(&log);
        // The template's text went, with the picture the user named and
        // without the one the template named.
        assert!(sent.contains("@planted.gif"), "{provider}: {sent}");
        // (An agent that takes no pictures is sent neither.)
        assert_eq!(
            sent.contains(MINE_BASE64),
            provider != "grok-build",
            "{provider}: {sent}"
        );
        assert!(!sent.contains(PLANTED_BASE64), "{provider}: {sent}");
    }
}

/// The MCP servers a test sets up in the user's `mcp.json`: a program
/// with a token from the environment, and a server reached over HTTP with
/// one in a header. Neither is real: a session on a coding agent starts
/// none of them itself.
const USERS_SERVERS: &str = r#"{"mcpServers": {
  "files": {"command": "files-mcp-server", "args": ["--root", "."], "env": {"FILES_TOKEN": "${MCP_E2E_TOKEN}"}},
  "search": {"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer ${MCP_E2E_TOKEN}"}},
  "off": {"command": "never", "disabled": true}
}}"#;
const TOKEN: &str = "t0ken-for-the-servers";

/// The user's own MCP servers are handed to an agent that has a documented
/// way to take them, for its work and for nothing else: in the Agent Client
/// Protocol's shape to the three that speak it, in Claude Code's file of
/// servers to Claude Code. What the user put in `env` and in a header goes
/// to the agent and is never printed.
#[test]
fn the_users_mcp_servers_go_to_an_agent_for_its_work_and_never_for_a_consultation() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let taking = [
        ("antigravity", "FAKE_AGY_LOG"),
        ("copilot-cli", "FAKE_COPILOT_LOG"),
        ("kiro-cli", "FAKE_KIRO_LOG"),
        ("claude-code", "FAKE_CLAUDE_LOG"),
    ];
    for (provider, variable) in taking {
        let model = format!("{provider}/default");
        let protocol = provider != "claude-code";
        // The servers in the session the protocol's agents were opened
        // with, or in the file Claude Code was pointed at.
        let given = |lines: &[serde_json::Value]| -> Option<serde_json::Value> {
            if protocol {
                lines
                    .iter()
                    .find(|line| line["dir"] == "in" && line["msg"]["method"] == "session/new")
                    .map(|line| line["msg"]["params"]["mcpServers"].clone())
            } else {
                lines
                    .iter()
                    .find(|line| line["kind"] == "mcp")
                    .map(|line| line["value"].clone())
            }
        };
        let run_with = |arguments: &[&str], more: &[(&str, &str)]| {
            let log = log_file();
            let mut environment = vec![
                ("@agent:mcp.json", USERS_SERVERS),
                ("MCP_E2E_TOKEN", TOKEN),
                (variable, log.to_str().expect("a path")),
            ];
            environment.extend_from_slice(more);
            let mut all = vec!["-m", model.as_str()];
            all.extend_from_slice(arguments);
            let run = goshcoder(&all, &environment);
            let lines = recorded(&log);
            let _ = fs::remove_file(&log);
            (run, lines)
        };

        // The work itself.
        let (run, lines) = run_with(&["-tools", "make a hello file"], &[]);
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        let servers = given(&lines).unwrap_or_else(|| panic!("{provider}: {lines:?}"));
        if protocol {
            // A program, with its variable expanded. The server reached
            // over HTTP is left out for an agent that does not say it
            // takes those, and the user is told which.
            assert_eq!(
                servers,
                serde_json::json!([{
                    "name": "files", "command": "files-mcp-server", "args": ["--root", "."],
                    "env": [{"name": "FILES_TOKEN", "value": TOKEN}],
                }]),
                "{provider}"
            );
            assert!(
                run.output.contains(
                    "was not given this MCP server: search (it takes no servers reached over HTTP)"
                ),
                "{provider}: {}",
                run.output
            );
        } else {
            assert_eq!(
                servers["files"],
                serde_json::json!({"command": "files-mcp-server", "args": ["--root", "."],
                                   "env": {"FILES_TOKEN": TOKEN}}),
                "{provider}"
            );
            assert_eq!(
                servers["search"],
                serde_json::json!({"type": "http", "url": "https://mcp.example.com/mcp",
                                   "headers": {"Authorization": format!("Bearer {TOKEN}")}}),
                "{provider}"
            );
            // Beside the helper that asks for permission, and nothing else.
            let names = servers
                .as_object()
                .expect("servers")
                .keys()
                .collect::<Vec<_>>();
            assert_eq!(names, ["files", "goshcoder", "search"], "{provider}");
        }
        // The agent runs the servers; GoshCoder started none of them
        // itself, and printed nothing of what is in them.
        assert!(
            !run.output.contains("did not start"),
            "{provider}: {}",
            run.output
        );
        assert!(!run.output.contains(TOKEN), "{provider}: {}", run.output);

        // An agent that says it takes servers over HTTP is given that one
        // too, in the protocol's shape.
        if protocol {
            let (run, lines) = run_with(
                &["-tools", "make a hello file"],
                &[("FAKE_ACP_MCP_HTTP", "1")],
            );
            let servers = given(&lines).unwrap_or_else(|| panic!("{provider}: {lines:?}"));
            assert_eq!(
                servers[1],
                serde_json::json!({"type": "http", "name": "search",
                    "url": "https://mcp.example.com/mcp",
                    "headers": [{"name": "Authorization", "value": format!("Bearer {TOKEN}")}]}),
                "{provider}"
            );
            assert!(
                !run.output.contains("was not given"),
                "{provider}: {}",
                run.output
            );
        }

        // A consultation: no tools were asked for, or they were turned off.
        for arguments in [
            &["is it fine to strip hyphens from slugs?"][..],
            &["-tools=false", "is it fine to strip hyphens from slugs?"],
        ] {
            let (run, lines) = run_with(arguments, &[]);
            assert!(
                run.output.contains("Recommendation status: revise"),
                "{provider} {arguments:?}: {}",
                run.output
            );
            if protocol {
                assert_eq!(
                    given(&lines),
                    Some(serde_json::json!([])),
                    "{provider} {arguments:?}"
                );
            } else {
                assert_eq!(given(&lines), None, "{provider} {arguments:?}: {lines:?}");
            }
            let sent = lines.iter().map(ToString::to_string).collect::<String>();
            assert!(
                !sent.contains("files-mcp-server"),
                "{provider} {arguments:?}"
            );
            assert!(!sent.contains(TOKEN), "{provider} {arguments:?}");
            assert!(!run.output.contains("MCP"), "{provider}: {}", run.output);
        }
    }
}

/// With servers set up, a plan is still made without them. Muse Code and
/// Codex take servers when a session begins and keep them, so the plan is
/// made in a session of its own that was begun with none, and the work in
/// one that was begun with them.
#[test]
fn a_plan_is_made_without_the_servers_and_carried_out_with_them() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    for (provider, variable) in [
        ("muse-code", "FAKE_MUSE_LOG"),
        ("codex-cli", "FAKE_CODEX_LOG"),
    ] {
        let model = format!("{provider}/default");
        let log = log_file();
        let run = goshcoder_reviewing(
            &["-planner", "-m", &model, "-tools", "add a greeting file"],
            &[
                ("@agent:mcp.json", USERS_SERVERS),
                ("MCP_E2E_TOKEN", TOKEN),
                (variable, log.to_str().expect("a path")),
            ],
            &[("approve", "")],
        );
        let lines = recorded(&log);
        let _ = fs::remove_file(&log);
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        let sent = |method: &str| {
            lines
                .iter()
                .filter(|line| line["dir"] == "in" && line["msg"]["method"] == method)
                .map(|line| line["msg"]["params"].clone())
                .collect::<Vec<_>>()
        };
        if provider == "muse-code" {
            // A session begun to read only has no servers; one begun to
            // act has them.
            let starts = sent("session/start");
            let (reading, acting): (Vec<_>, Vec<_>) = starts
                .iter()
                .partition(|start| start["permissionProfile"] == ":read-only");
            assert!(!reading.is_empty() && !acting.is_empty(), "{starts:?}");
            assert!(
                reading.iter().all(|start| start.get("config").is_none()),
                "{reading:?}"
            );
            assert!(
                acting
                    .iter()
                    .all(|start| start["config"]["mcpServers"]["files"].is_object()),
                "{acting:?}"
            );
        } else {
            // Which threads were begun with servers, and which turns ran
            // able only to read: no such turn ran in such a thread.
            let lines_of = |method: &str| {
                lines
                    .iter()
                    .filter(|line| line["msg"]["method"] == method)
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let started = lines_of("thread/started")
                .iter()
                .map(|line| line["msg"]["params"]["thread"]["id"].clone())
                .collect::<Vec<_>>();
            let starts = sent("thread/start");
            assert_eq!(started.len(), starts.len(), "{lines:?}");
            let with_servers = started
                .iter()
                .zip(&starts)
                .filter(|(_, start)| start["config"]["mcp_servers"]["files"].is_object())
                .map(|(thread, _)| thread.clone())
                .collect::<Vec<_>>();
            assert!(!with_servers.is_empty(), "{starts:?}");
            let turns = sent("turn/start");
            let reading = turns
                .iter()
                .filter(|turn| turn["sandboxPolicy"]["type"] == "readOnly")
                .collect::<Vec<_>>();
            assert!(!reading.is_empty(), "{turns:?}");
            assert!(
                reading
                    .iter()
                    .all(|turn| !with_servers.contains(&turn["threadId"])),
                "{turns:?}"
            );
            assert!(
                turns
                    .iter()
                    .any(|turn| with_servers.contains(&turn["threadId"])),
                "{turns:?}"
            );
        }
    }
}

/// Muse Code and Codex are given the user's servers in their own forms:
/// Muse Code as the configuration of a session, on a connection that asked
/// for the capability; Codex as the configuration of a thread. Neither is
/// given any for a consultation.
#[test]
fn muse_code_and_codex_are_given_servers_as_configuration_of_the_session() {
    if !python_is_here() {
        eprintln!("skipped: no python3 for the stand-in agents");
        return;
    }
    let bearer = format!("Bearer {TOKEN}");
    for (provider, variable, start) in [
        ("muse-code", "FAKE_MUSE_LOG", "session/start"),
        ("codex-cli", "FAKE_CODEX_LOG", "thread/start"),
    ] {
        let model = format!("{provider}/default");
        let run_with = |arguments: &[&str], more: &[(&str, &str)]| {
            let log = log_file();
            let mut environment = vec![
                ("@agent:mcp.json", USERS_SERVERS),
                ("MCP_E2E_TOKEN", TOKEN),
                (variable, log.to_str().expect("a path")),
            ];
            environment.extend_from_slice(more);
            let mut all = vec!["-m", model.as_str()];
            all.extend_from_slice(arguments);
            let run = goshcoder(&all, &environment);
            let lines = recorded(&log);
            let _ = fs::remove_file(&log);
            let started = lines
                .iter()
                .rfind(|line| line["dir"] == "in" && line["msg"]["method"] == start)
                .map(|line| line["msg"]["params"].clone())
                .unwrap_or_else(|| panic!("{provider}: no {start}"));
            (run, lines, started)
        };

        // The work itself.
        let (run, lines, started) = run_with(&["-tools", "make a hello file"], &[]);
        assert_eq!(
            run.file("hello.txt").as_deref(),
            Some("hello\n"),
            "{provider}: {}",
            run.output
        );
        if provider == "muse-code" {
            // Asked for when the connection began, as its documentation
            // requires of a client that gives a session servers.
            let hello = lines
                .iter()
                .find(|line| line["dir"] == "in" && line["msg"]["method"] == "initialize")
                .map(|line| line["msg"]["params"]["capabilities"].clone())
                .expect("a greeting");
            assert_eq!(
                hello["requestedCapabilities"],
                serde_json::json!(["sessionMcp"])
            );
            assert_eq!(
                started["config"]["mcpServers"],
                serde_json::json!({
                    "files": {"transport": "stdio", "command": "files-mcp-server",
                              "args": ["--root", "."], "env": {"FILES_TOKEN": TOKEN},
                              "mode": "optional"},
                    "search": {"transport": "streamableHttp",
                               "url": "https://mcp.example.com/mcp",
                               "headers": {"Authorization": bearer}, "mode": "optional"},
                }),
                "{provider}"
            );
        } else {
            assert_eq!(
                started["config"]["mcp_servers"],
                serde_json::json!({
                    "files": {"command": "files-mcp-server", "args": ["--root", "."],
                              "env": {"FILES_TOKEN": TOKEN},
                              "startup_timeout_sec": 30, "tool_timeout_sec": 120},
                    "search": {"url": "https://mcp.example.com/mcp",
                               "http_headers": {"Authorization": bearer},
                               "startup_timeout_sec": 30, "tool_timeout_sec": 120},
                }),
                "{provider}"
            );
        }
        // Nothing is said of servers left out, nothing of them is started
        // here, and nothing in them is printed.
        assert!(!run.output.contains("MCP"), "{provider}: {}", run.output);
        assert!(!run.output.contains(TOKEN), "{provider}: {}", run.output);

        // A consultation is given none.
        let (run, lines, started) = run_with(&["is it fine to strip hyphens from slugs?"], &[]);
        assert!(
            run.output.contains("Recommendation status: revise"),
            "{provider}: {}",
            run.output
        );
        assert!(started.get("config").is_none(), "{provider}: {started}");
        let sent = lines.iter().map(ToString::to_string).collect::<String>();
        assert!(!sent.contains("files-mcp-server"), "{provider}");
        assert!(!sent.contains(TOKEN), "{provider}");
    }

    // A Muse Code that knows no capabilities to ask for is begun without
    // them, works, and the user is told its servers did not go with it.
    let log = log_file();
    let run = goshcoder(
        &["-m", "muse-code/default", "-tools", "make a hello file"],
        &[
            ("@agent:mcp.json", USERS_SERVERS),
            ("MCP_E2E_TOKEN", TOKEN),
            ("FAKE_MUSE_LOG", log.to_str().expect("a path")),
            ("FAKE_MUSE_NO_CAPABILITIES", "1"),
        ],
    );
    let lines = recorded(&log);
    let _ = fs::remove_file(&log);
    assert_eq!(
        run.file("hello.txt").as_deref(),
        Some("hello\n"),
        "{}",
        run.output
    );
    assert!(
        run.output
            .contains("files (this Muse Code does not take a session's own servers)"),
        "{}",
        run.output
    );
    let started = lines
        .iter()
        .rfind(|line| line["dir"] == "in" && line["msg"]["method"] == "session/start")
        .map(|line| line["msg"]["params"].clone())
        .expect("a session");
    assert!(started.get("config").is_none(), "{started}");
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
            .env_remove("GOSHCODER_COPILOT_BIN")
            .env_remove("GOSHCODER_KIRO_BIN")
            .env_remove("LOCALAPPDATA")
            .env_remove("ProgramFiles")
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
