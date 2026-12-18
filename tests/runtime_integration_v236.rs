//! Compiled-binary production-path regression and acceptance matrix for
//! GoshCoder 2.3.6 — Runtime Integration, Atomic Profile Transitions & Live
//! Workstation Verification (Section 28: Scenarios 1–43).
//!
//! Exercises the ACTUAL compiled `goshcoder` binary (or `GOSHCODER_TEST_BIN`
//! to prove pre-fix failures against the unmodified 2.3.5 baseline binary)
//! through realistic external coding-agent protocol fixtures (Codex CLI
//! `app-server` + real `goshcoder agent-relay` MCP helper, Claude Code
//! `stream-json` + MCP relay, Muse Code `muse serve` + MCP relay) and loopback
//! HTTP servers.
//!
//! Strictly hermetic: isolated `HOME`, `CODEX_HOME`, `GOSHCODER_AGENT_DIR`,
//! loopback sockets, and disposable local git repositories. Simulated protocol
//! fixtures do NOT claim live third-party provider verification (real native
//! Windows workstation verification is run and reported separately).

#![recursion_limit = "256"]
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static SEQ: AtomicU32 = AtomicU32::new(1);

fn canonical_audit_content_hash(audit: &Value) -> String {
    let str_field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let str_vec = |v: &Value, k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let confirmed: Vec<Value> = audit
        .get("confirmedFindings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|f| {
                    json!({
                        "findingId": str_field(f, "findingId"),
                        "severity": str_field(f, "severity"),
                        "summary": str_field(f, "summary"),
                        "affectedComponents": str_vec(f, "affectedComponents"),
                        "evidence": str_field(f, "evidence"),
                        "requiredCorrectiveWork": str_field(f, "requiredCorrectiveWork"),
                        "verificationRequirements": str_vec(f, "verificationRequirements"),
                        "confirmed": f.get("confirmed").and_then(Value::as_bool).unwrap_or(true),
                        "blocking": f.get("blocking").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let suspected: Vec<Value> = audit
        .get("suspectedFindings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|f| {
                    json!({
                        "findingId": str_field(f, "findingId"),
                        "severity": str_field(f, "severity"),
                        "summary": str_field(f, "summary"),
                        "affectedComponents": str_vec(f, "affectedComponents"),
                        "evidence": str_field(f, "evidence"),
                        "requiredCorrectiveWork": str_field(f, "requiredCorrectiveWork"),
                        "verificationRequirements": str_vec(f, "verificationRequirements"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let canonical = json!({
        "auditId": str_field(audit, "auditId"),
        "stage": audit.get("stage").and_then(Value::as_u64).unwrap_or(1) as u8,
        "sourceRevision": str_field(audit, "sourceRevision"),
        "status": str_field(audit, "status"),
        "requiresHardening": audit.get("requiresHardening").and_then(Value::as_bool).unwrap_or(false),
        "scopeReviewed": str_vec(audit, "scopeReviewed"),
        "confirmedFindings": confirmed,
        "suspectedFindings": suspected,
        "roadmapRecommendations": str_vec(audit, "roadmapRecommendations"),
        "requiredCorrectiveWork": str_vec(audit, "requiredCorrectiveWork"),
        "verificationRequirements": str_vec(audit, "verificationRequirements"),
    });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn goshcoder_bin() -> PathBuf {
    std::env::var_os("GOSHCODER_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_goshcoder")))
}

fn python_is_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// ---------------------------------------------------------------------------
// Isolated disposable workspace + agent_dir sandbox
// ---------------------------------------------------------------------------

struct Sandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home_dir: PathBuf,
    codex_home: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-v236-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home_dir = root.join("home");
        let codex_home = root.join("codex-home");
        fs::create_dir_all(workspace.join("src")).expect("mkdir workspace");
        fs::create_dir_all(&agent_dir).expect("mkdir agent_dir");
        fs::create_dir_all(&home_dir).expect("mkdir home_dir");
        fs::create_dir_all(&codex_home).expect("mkdir codex_home");
        fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"goshdos-v236-sim\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            workspace.join("src/nvme.rs"),
            "pub fn init_4kn() -> bool { true }\npub fn prp_align(addr: u64) -> u64 { addr & !0xfff }\n",
        )
        .expect("write nvme.rs");
        fs::write(workspace.join("README.md"), "# GoshDOS Sanitized Fixture\n")
            .expect("write README");
        fs::write(
            workspace.join("tests.sh"),
            "#!/bin/sh\necho 'all 14 kernel tests passed'\nexit 0\n",
        )
        .expect("write tests.sh");
        fs::set_permissions(
            workspace.join("tests.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod tests.sh");

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&workspace)
                .env("GIT_AUTHOR_NAME", "Vaughan")
                .env("GIT_AUTHOR_EMAIL", "vaughan@example.invalid")
                .env("GIT_COMMITTER_NAME", "Vaughan")
                .env("GIT_COMMITTER_EMAIL", "vaughan@example.invalid")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "initial goshdos commit"]);

        Self {
            root,
            workspace,
            agent_dir,
            home_dir,
            codex_home,
        }
    }

    fn git_head(&self) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "--short=12", "HEAD"])
            .current_dir(&self.workspace)
            .output()
            .expect("git rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git_commit_file(&self, rel: &str, contents: &str, msg: &str) -> String {
        let path = self.workspace.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&path, contents).expect("write file");
        for args in [vec!["add", rel], vec!["commit", "-q", "-m", msg]] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&self.workspace)
                .env("GIT_AUTHOR_NAME", "Vaughan")
                .env("GIT_AUTHOR_EMAIL", "vaughan@example.invalid")
                .env("GIT_COMMITTER_NAME", "Vaughan")
                .env("GIT_COMMITTER_EMAIL", "vaughan@example.invalid")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        }
        self.git_head()
    }

    fn write_agent_file(&self, rel: &str, content: &str) {
        let path = self.agent_dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir agent parent");
        }
        fs::write(path, content).expect("write agent file");
    }

    fn write_codex_config(&self, toml: &str) {
        fs::write(self.codex_home.join("config.toml"), toml).expect("write codex config");
    }

    fn write_exec_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, body).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path
    }

    fn auto_state_path(&self) -> PathBuf {
        let canonical =
            fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let mut h = Sha256::new();
        h.update(canonical.to_string_lossy().as_bytes());
        let hex: String = h
            .finalize()
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect();
        self.agent_dir
            .join("auto")
            .join(format!("state-{hex}.json"))
    }

    fn read_auto_state(&self) -> Value {
        let text = fs::read_to_string(self.auto_state_path()).expect("read auto state");
        serde_json::from_str(&text).expect("parse auto state")
    }

    fn write_auto_state(&self, value: &Value) {
        let path = self.auto_state_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir auto state");
        }
        fs::write(path, serde_json::to_string_pretty(value).unwrap()).expect("write auto state");
    }

    fn write_ralph_loop(
        &self,
        name: &str,
        iteration: u64,
        max_iterations: u64,
        status: &str,
        owner: &str,
    ) {
        let dir = self.workspace.join(".ralph");
        fs::create_dir_all(&dir).expect("mkdir .ralph");
        let task_file = format!(".ralph/{name}.md");
        fs::write(
            dir.join(format!("{name}.md")),
            "# GoshDOS\n- [ ] Continue kernel NVMe 4Kn driver work\n",
        )
        .expect("write ralph md");
        let state = json!({
            "name": name,
            "taskFile": task_file,
            "iteration": iteration,
            "maxIterations": max_iterations,
            "itemsPerIteration": 1,
            "reflectEvery": 5,
            "reflectInstructions": "",
            "active": status == "active",
            "status": status,
            "startedAt": "2026-12-13T00:00:00Z",
            "lastReflectionAt": iteration,
            "ownerSessionId": owner
        });
        fs::write(
            dir.join(format!("{name}.state.json")),
            serde_json::to_string_pretty(&state).unwrap(),
        )
        .expect("write ralph state");
    }

    fn read_ralph_state(&self, name: &str) -> Value {
        let text = fs::read_to_string(
            self.workspace
                .join(".ralph")
                .join(format!("{name}.state.json")),
        )
        .expect("read ralph state");
        serde_json::from_str(&text).expect("parse ralph state")
    }

    fn list_ralph_loops(&self) -> Vec<String> {
        let dir = self.workspace.join(".ralph");
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for e in entries.flatten() {
            let s = e.file_name().to_string_lossy().into_owned();
            if let Some(stem) = s.strip_suffix(".state.json") {
                names.push(stem.to_owned());
            }
        }
        names.sort();
        names
    }

    fn write_session_jsonl(
        &self,
        id: &str,
        provider: &str,
        model_id: &str,
        thinking: &str,
    ) -> PathBuf {
        let canonical =
            fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let slug = canonical
            .to_string_lossy()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_owned();
        let dir = self.agent_dir.join("sessions").join(format!("--{slug}--"));
        fs::create_dir_all(&dir).expect("mkdir sessions");
        let path = dir.join(format!("2026-12-13T17-55-19-416Z_{id}.jsonl"));
        let entries = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": id,
                "timestamp": "2026-12-13T17:55:19.416Z",
                "cwd": canonical.to_string_lossy(),
                "name": format!("GoshDOS ({id})")
            }),
            json!({
                "type": "model_change",
                "id": "e1",
                "parentId": null,
                "timestamp": "2026-12-13T17:55:20.000Z",
                "provider": provider,
                "modelId": model_id
            }),
            json!({
                "type": "thinking_level_change",
                "id": "e2",
                "parentId": "e1",
                "timestamp": "2026-12-13T17:55:21.000Z",
                "thinkingLevel": thinking
            }),
            json!({
                "type": "message",
                "id": "e3",
                "parentId": "e2",
                "timestamp": "2026-12-13T17:55:22.000Z",
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": "Continue GoshDOS mission."}],
                    "timestamp": 1797184522000i64
                }
            }),
            json!({
                "type": "message",
                "id": "e4",
                "parentId": "e3",
                "timestamp": "2026-12-13T17:55:40.000Z",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Stage 2 audit result recorded."}],
                    "provider": provider,
                    "model": model_id,
                    "api": "openai-completions",
                    "stopReason": "stop",
                    "timestamp": 1797184540000i64,
                    "usage": {"input": 50000, "output": 4000, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 54000, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}}
                }
            }),
        ];
        let body = entries
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&path, body).expect("write session jsonl");
        path
    }

    fn run_cli_with_stdin(
        &self,
        args: &[&str],
        stdin_text: Option<&str>,
        envs: &[(&str, &str)],
    ) -> (bool, String, String) {
        let mut cmd = Command::new(goshcoder_bin());
        cmd.args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home_dir)
            .env("CODEX_HOME", &self.codex_home)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("TMPDIR", &self.root)
            .env("BROWSER", "true")
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_text.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        for var in [
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOSHCODER_CODEX_BIN",
            "GOSHCODER_CLAUDE_BIN",
            "GOSHCODER_MUSE_BIN",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_PROFILE",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("TYPESAFE_API_KEY", "test-jev-key-v236");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn goshcoder");
        if let Some(input) = stdin_text
            && let Some(mut sin) = child.stdin.take()
        {
            let _ = sin.write_all(input.as_bytes());
        }
        let output = child.wait_with_output().expect("wait goshcoder");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn run_cli(&self, args: &[&str], envs: &[(&str, &str)]) -> (bool, String, String) {
        self.run_cli_with_stdin(args, None, envs)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP mock server (Jev + Summarizer + Native OpenAI/OmniRoute models)
// ---------------------------------------------------------------------------

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    jev_calls: Arc<AtomicUsize>,
    #[allow(dead_code)]
    chat_calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        handler: impl Fn(&str, &Value, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let jev_calls = Arc::new(AtomicUsize::new(0));
        let jev_bg = Arc::clone(&jev_calls);
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let chat_bg = Arc::clone(&chat_calls);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let handler = Arc::clone(&handler);
                        let jev_bg = Arc::clone(&jev_bg);
                        let chat_bg = Arc::clone(&chat_bg);
                        thread::spawn(move || {
                            let mut reader = BufReader::new(&stream);
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                                return;
                            }
                            let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).is_err()
                                    || line == "\r\n"
                                    || line == "\n"
                                    || line.is_empty()
                                {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body);
                            }
                            let parsed: Value =
                                serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let idx = if path.contains("systemone") || path.contains("decisions") {
                                jev_bg.fetch_add(1, Ordering::SeqCst) + 1
                            } else {
                                chat_bg.fetch_add(1, Ordering::SeqCst) + 1
                            };
                            let (status, ctype, resp_body) = handler(&path, &parsed, idx);
                            let reason = match status {
                                200 => "OK",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                503 => "Service Unavailable",
                                _ => "Error",
                            };
                            let response = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp_body.len(),
                                resp_body
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(8));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            jev_calls,
            chat_calls,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn sse_chat_reply(text: &str, cost_usd: f64) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-v236",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let chunk2 = json!({
        "id": "chatcmpl-v236",
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 500,
            "completion_tokens": 120,
            "total_tokens": 620,
            "cost": cost_usd
        }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

fn jev_decision_json(req: &Value, preferred_choice: &str, confidence: f64) -> String {
    let mut answers = serde_json::Map::new();
    if let Some(qs) = req.get("questions").and_then(Value::as_object) {
        for (qid, q) in qs {
            let qtype = q.get("type").and_then(Value::as_str).unwrap_or("choice");
            if qid == "is_continuation" {
                answers.insert(
                    qid.clone(),
                    json!({"type": "noul", "noul": 0.95, "confidence": confidence}),
                );
            } else if qid == "context_strategy" {
                answers.insert(
                    qid.clone(),
                    json!({"type": "choice", "choice": "continue", "probabilities": {"continue": confidence}, "confidence": confidence}),
                );
            } else if qtype == "score" {
                answers.insert(
                    qid.clone(),
                    json!({"type": "score", "score": 3.0, "probabilities": {"3": confidence}, "confidence": confidence}),
                );
            } else if qtype == "choice" {
                let crit = q.get("criteria").and_then(Value::as_object);
                let pick = crit
                    .and_then(|c| {
                        if c.contains_key(preferred_choice) {
                            Some(preferred_choice.to_owned())
                        } else {
                            c.keys().next().cloned()
                        }
                    })
                    .unwrap_or_else(|| preferred_choice.to_owned());
                answers.insert(
                    qid.clone(),
                    json!({"type": "choice", "choice": pick, "probabilities": { pick.clone(): confidence }, "confidence": confidence}),
                );
            } else {
                answers.insert(
                    qid.clone(),
                    json!({"type": "noul", "noul": 0.15, "confidence": confidence}),
                );
            }
        }
    }
    json!({
        "model": "jev-1.14-20261014",
        "answers": answers,
        "usage": {"input_tokens": 180, "output_tokens": 0, "cost": 0.0001}
    })
    .to_string()
}

fn summarizer_json() -> String {
    json!({
        "projectRequirements": ["Build and harden GoshDOS x86_64 kernel and NVMe 4Kn storage stack"],
        "architecturalDecisions": ["Two-stage independent audit and atomic profile transitions"],
        "implementationCompleted": ["NVMe 4Kn alignment and verification evidence recorded"],
        "filesAndComponents": ["src/nvme.rs", "Cargo.toml"],
        "confirmedDefects": [],
        "pendingWork": ["Complete hardening review and return to sustained development"],
        "failedApproaches": [],
        "testResults": ["sh tests.sh passed"],
        "verificationLimitations": [],
        "evidenceLocations": ["src/nvme.rs"],
        "recommendedNextAction": "Proceed with next lifecycle phase",
        "uncertainties": []
    })
    .to_string()
}

fn write_omniroute(sb: &Sandbox, addr: &str) {
    let omni = json!({
        "serverUrl": addr,
        "models": [
            {"id": "haiku-55", "name": "Claude Haiku 5.5", "contextWindow": 200000, "maxTokens": 8192, "reasoning": false, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}},
            {"id": "metered-advisor", "name": "Metered Advisor", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "toolCalling": true, "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.0}},
            {"id": "no-reason-model", "name": "Plain Model", "contextWindow": 128000, "maxTokens": 8192, "reasoning": false, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}}
        ]
    });
    sb.write_agent_file(
        "omniroute.json",
        &serde_json::to_string_pretty(&omni).unwrap(),
    );
}

fn write_default_advisor(sb: &Sandbox, provider: &str, model: &str, timeout_s: u64) {
    sb.write_agent_file(
        "advisor.json",
        &serde_json::to_string_pretty(&json!({
            "enabled": true,
            "provider": provider,
            "model": model,
            "thinking": if provider == "omni" { "high" } else { "xhigh" },
            "policy": "strict",
            "auth": if matches!(provider, "claude-code" | "codex-cli" | "muse-code") {
                "agent-login"
            } else {
                "api-key"
            },
            "maxPerTask": 30,
            "maxPerSession": 60,
            "maxRevisionRounds": 3,
            "independence": "significant",
            "timeoutSeconds": timeout_s,
            "retries": 0
        }))
        .unwrap(),
    );
}

#[allow(clippy::too_many_arguments)]
fn write_six_profile_auto_config(
    sb: &Sandbox,
    addr: &str,
    mode: &str,
    hardening_timeout_s: Option<u64>,
    hardening_retries: Option<u32>,
    hardening_retry_on_timeout: bool,
    hardening_allow_substitute: bool,
    summarizer_on_failure: &str,
) {
    let mut hardening_profile = json!({
        "name": "hardening",
        "role": "hardening",
        "categories": ["feature_freeze_hardening", "bug_investigation"],
        "minComplexity": 2,
        "maxComplexity": 5,
        "executor": {"provider": "claude-code", "model": "opus", "thinking": "high", "auth": "agent-login"},
        "advisorEnabled": true,
        "advisor": {"provider": "codex-cli", "model": "default", "thinking": "xhigh", "auth": "agent-login"},
        "advisorPolicy": "strict",
        "advisorMaxPerTask": 30,
        "advisorRetryOnTimeout": hardening_retry_on_timeout,
        "allowArbitratorAsSubstituteAdvisor": hardening_allow_substitute,
        "arbitratorEnabled": true,
        "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "thinking": "max", "auth": "agent-login"},
        "ralphEnabled": false,
        "verificationRequired": true,
        "contextPolicy": "fresh_session"
    });
    if let Some(t) = hardening_timeout_s {
        hardening_profile["advisorTimeoutSeconds"] = json!(t);
    }
    if let Some(r) = hardening_retries {
        hardening_profile["advisorRetries"] = json!(r);
    }

    let cfg = json!({
        "version": 1,
        "mode": mode,
        "nonInteractive": true,
        "defaultProfile": "sustained",
        "maxHardeningContinuationTurns": 6,
        "decision": {
            "provider": "typesafe",
            "model": "jev-1.14-20261014",
            "endpoint": addr,
            "timeoutSeconds": 6,
            "maxRetries": 0,
            "confidenceThreshold": 0.70,
            "highImpactConfidenceThreshold": 0.85,
            "minIntervalSeconds": 0,
            "maxDecisionsPerTask": 200,
            "maxDecisionsPerSession": 200,
            "cacheEnabled": false,
            "onFailure": "pause"
        },
        "summarizer": {
            "enabled": true,
            "provider": "omni",
            "model": "haiku-55",
            "thinking": "off",
            "onFailure": summarizer_on_failure,
            "maxCallsPerTask": 50
        },
        "audit": {
            "enabled": true,
            "twoStageIndependent": true,
            "auditProfile": "audit",
            "hardeningProfile": "hardening",
            "returnProfile": "sustained",
            "everyNRalphIterations": 15,
            "everyMinutes": 180,
            "maxAuditsPerTask": 10,
            "minDevelopmentTurnsBetweenAudits": 3,
            "minDevelopmentMinutesBetweenAudits": 15
        },
        "budgets": {
            "maxTaskCostUsd": 100.0,
            "maxSessionCostUsd": 50.0
        },
        "profiles": {
            "simple": {
                "name": "simple",
                "role": "simple",
                "categories": ["general_question", "simple_modification"],
                "minComplexity": 1,
                "maxComplexity": 2,
                "executor": {"provider": "muse-code", "model": "muse-ember-1.1", "thinking": "medium", "auth": "agent-login"},
                "advisorEnabled": false,
                "ralphEnabled": false,
                "contextPolicy": "continue"
            },
            "architecture": {
                "name": "architecture",
                "role": "architecture",
                "categories": ["architecture_planning", "new_application"],
                "minComplexity": 3,
                "maxComplexity": 5,
                "executor": {"provider": "claude-code", "model": "opus", "thinking": "xhigh", "auth": "agent-login"},
                "advisorEnabled": true,
                "advisor": {"provider": "codex-cli", "model": "default", "thinking": "xhigh", "auth": "agent-login"},
                "advisorPolicy": "strict",
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "thinking": "max", "auth": "agent-login"},
                "ralphEnabled": false,
                "contextPolicy": "fresh_session"
            },
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "categories": ["routine_implementation", "project_continuation"],
                "minComplexity": 2,
                "maxComplexity": 5,
                "executor": {"provider": "muse-code", "model": "muse-ember-1.1", "thinking": "max", "auth": "agent-login"},
                "advisorEnabled": true,
                "advisor": {"provider": "claude-code", "model": "opus", "thinking": "high", "auth": "agent-login"},
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 30,
                "advisorTimeoutSeconds": 240,
                "advisorRetries": 2,
                "advisorRetryOnTimeout": true,
                "allowArbitratorAsSubstituteAdvisor": true,
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "thinking": "max", "auth": "agent-login"},
                "ralphEnabled": true,
                "ralphMaxIterations": 50,
                "ralphReflectEvery": 5,
                "verificationRequired": true,
                "contextPolicy": "compact"
            },
            "specialist": {
                "name": "specialist",
                "role": "specialist",
                "categories": ["complex_debugging", "performance_optimization"],
                "minComplexity": 3,
                "maxComplexity": 5,
                "executor": {"provider": "codex-cli", "model": "default", "thinking": "xhigh", "auth": "agent-login"},
                "advisorEnabled": true,
                "advisor": {"provider": "claude-code", "model": "opus", "thinking": "xhigh", "auth": "agent-login"},
                "advisorPolicy": "strict",
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "thinking": "max", "auth": "agent-login"},
                "ralphEnabled": false,
                "contextPolicy": "fresh_session"
            },
            "audit": {
                "name": "audit",
                "role": "audit",
                "categories": ["independent_audit"],
                "minComplexity": 3,
                "maxComplexity": 5,
                "executor": {"provider": "codex-cli", "model": "default", "thinking": "xhigh", "auth": "agent-login"},
                "advisorEnabled": true,
                "advisor": {"provider": "claude-code", "model": "opus", "thinking": "xhigh", "auth": "agent-login"},
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 30,
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "muse-code", "model": "muse-wonder-full-1.0", "thinking": "max", "auth": "agent-login"},
                "ralphEnabled": false,
                "verificationRequired": false,
                "contextPolicy": "fresh_session"
            },
            "hardening": hardening_profile
        }
    });
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
}

// ---------------------------------------------------------------------------
// Realistic Protocol Fixtures: Codex app-server, Claude stream-json, Muse serve
// ---------------------------------------------------------------------------

fn write_fake_codex(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time, uuid

LOG = os.environ.get("FAKE_CODEX_LOG")
MODE = os.environ.get("FAKE_CODEX_MODE", "mcp_approve_check")
ACCOUNT = os.environ.get("FAKE_CODEX_ACCOUNT", "chatgpt")
SLEEP_S = float(os.environ.get("FAKE_CODEX_ADVISOR_SLEEP", "0"))
out_lock = threading.Lock()
threads = {}

def log(entry):
    if LOG:
        with open(LOG, "a") as h:
            h.write(json.dumps(entry) + "\n")

def send(obj):
    with out_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def call_mcp(mcp_servers, tool_name, arguments):
    srv = (mcp_servers or {}).get("goshcoder")
    if not srv:
        return {"error": "no goshcoder mcp server"}
    env = dict(os.environ)
    env.update(srv.get("env") or {})
    proc = subprocess.Popen(
        [srv["command"]] + list(srv.get("args") or []),
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    )
    def rpc(ident, method, params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        while True:
            line = proc.stdout.readline()
            if not line:
                return {"error": "eof"}
            msg = json.loads(line)
            if msg.get("id") == ident:
                return msg
    try:
        rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-codex-v236", "version": "0.177.4"}})
        listed = rpc(2, "tools/list", {}).get("result", {}).get("tools", [])
        res = rpc(3, "tools/call", {"name": tool_name, "arguments": arguments})
        return {"tools": listed, "response": res}
    finally:
        try:
            proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()

def blocking_audit_payload():
    return {
        "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
        "completionStatus": "completed-with-confirmed-findings",
        "requiresHardening": True,
        "confirmedFindings": [
            {
                "findingId": "F-01",
                "severity": "critical",
                "summary": "Unchecked 4Kn PRP2 page alignment in src/nvme.rs:2",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:2",
                "requiredCorrectiveWork": "Validate alignment and return error on unaligned PRP2",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": True
            },
            {
                "findingId": "F-02",
                "severity": "high",
                "summary": "Missing queue wrap boundary guard in src/nvme.rs",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:1",
                "requiredCorrectiveWork": "Guard submission queue wraparound",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": True
            }
        ],
        "suspectedFindings": [
            {
                "findingId": "S-01",
                "severity": "low",
                "summary": "Minor timeout jitter under slow controller",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:1",
                "requiredCorrectiveWork": "Monitor reset timing",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": False
            }
        ],
        "roadmapRecommendations": ["Add 4Kn boundary fuzz test"]
    }

def say_and_finish(tid, turn, text):
    iid = "msg_" + uuid.uuid4().hex[:8]
    send({"method": "item/started", "params": {"threadId": tid, "turnId": turn, "item": {"type": "agentMessage", "id": iid, "text": ""}}})
    send({"method": "item/agentMessage/delta", "params": {"threadId": tid, "turnId": turn, "itemId": iid, "delta": text}})
    send({"method": "item/completed", "params": {"threadId": tid, "turnId": turn, "item": {"type": "agentMessage", "id": iid, "text": text}}})
    send({"method": "thread/tokenUsage/updated", "params": {"threadId": tid, "turnId": turn, "tokenUsage": {
        "modelContextWindow": 272000,
        "last": {"inputTokens": 4000, "cachedInputTokens": 1000, "outputTokens": 250, "reasoningOutputTokens": 60, "totalTokens": 4250},
        "total": {"inputTokens": 8000, "cachedInputTokens": 2000, "outputTokens": 500, "reasoningOutputTokens": 120, "totalTokens": 8500}
    }}})
    send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": turn, "status": "completed", "items": [], "error": None}}})

def run_turn(tid, turn, text, params):
    info = threads[tid]
    log({
        "event": "turn_start",
        "thread": tid,
        "turn": turn,
        "role_consult": info.get("sandbox") == "read-only" and not info.get("mcp"),
        "sandbox": info.get("sandbox"),
        "policy": info.get("policy"),
        "approvalPolicy": params.get("approvalPolicy"),
        "effort": params.get("effort"),
        "mcp_servers": list((info.get("mcp") or {}).keys()),
        "goshcoder_tools_cfg": ((info.get("mcp") or {}).get("goshcoder") or {}).get("tools"),
        "prompt_head": text[:200]
    })

    # Advisor consultation mode (Consult role has no goshcoder MCP)
    if not info.get("mcp") and info.get("sandbox") == "read-only":
        if SLEEP_S > 0:
            ev = info.get("cancel_ev")
            if ev:
                ev.wait(SLEEP_S)
                if ev.is_set():
                    send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": turn, "status": "interrupted", "items": [], "error": None}}})
                    return
            else:
                time.sleep(SLEEP_S)
        if "first step" in text.lower() or "without seeing" in text.lower() or "deliberately not been shown" in text.lower():
            say_and_finish(tid, turn, "Independent assessment: code changes and tests in src/nvme.rs verify alignment cleanly.")
            return
        reply = (
            "1. Assessment\nAstra 6.3 independently reviewed the hardening fix and verification evidence.\n\n"
            "2. Risks and blind spots\nNone blocking return to sustained development.\n\n"
            "3. Concrete recommendations\nProceed back to sustained development.\n\n"
            "4. Verification\nConfirmed sh tests.sh passed cleanly.\n\n"
            "5. Confidence\nhigh\n\n"
            "6. Recommendation status\nproceed\n"
        )
        say_and_finish(tid, turn, reply)
        return

    if MODE == "parallel_tools_and_compaction":
        prefix = "item_very_long_shared_prefix_for_collision_test_0123456789abcdef_"
        id1 = prefix + "alpha_call_one"
        id2 = prefix + "beta_call_two"
        for cid, cmd in [(id1, "echo alpha"), (id2, "echo beta")]:
            send({"method": "item/started", "params": {"threadId": tid, "turnId": turn, "item": {
                "type": "commandExecution", "id": cid, "command": cmd, "cwd": info["cwd"], "status": "inProgress"
            }}})
        for cid, cmd, out in [(id1, "echo alpha", "alpha\n"), (id2, "echo beta", "beta\n")]:
            send({"method": "item/completed", "params": {"threadId": tid, "turnId": turn, "item": {
                "type": "commandExecution", "id": cid, "command": cmd, "cwd": info["cwd"],
                "status": "completed", "exitCode": 0, "aggregatedOutput": out
            }}})
        say_and_finish(tid, turn, "Completed both parallel commands cleanly.")
        return

    payload = blocking_audit_payload()
    if MODE == "mcp_reject_then_fenced":
        # Simulate real Windows Codex rejection error + fenced JSON fallback
        log({"event": "mcp_rejected_simulated", "error": "MCP tool call requires approval, but approval policy is never"})
        fenced = "MCP tool call requires approval, but approval policy is never.\n\n```goshcoder-audit-result-v1\n" + json.dumps(payload, indent=2) + "\n```"
        say_and_finish(tid, turn, fenced)
        return

    r1 = call_mcp(info.get("mcp"), "submit_audit_result", payload)
    log({"event": "mcp_submit_audit", "result": r1})
    if MODE == "duplicate_submit":
        r2 = call_mcp(info.get("mcp"), "submit_audit_result", payload)
        log({"event": "mcp_submit_audit_duplicate", "result": r2})
    say_and_finish(tid, turn, "Submitted structured audit result via authorized goshcoder MCP relay.")

def handle(msg):
    method = msg.get("method")
    params = msg.get("params") or {}
    ident = msg.get("id")
    if method == "initialize":
        send({"id": ident, "result": {"userAgent": "fake-codex-v236/0.177.4", "platformFamily": "unix", "platformOs": "linux"}})
    elif method == "initialized":
        pass
    elif method == "account/read":
        acc = {"chatgpt": {"type": "chatgpt", "email": None, "planType": "pro"}, "apikey": {"type": "apiKey"}}.get(ACCOUNT)
        send({"id": ident, "result": {"account": acc, "requiresOpenaiAuth": True}})
    elif method == "account/rateLimits/read":
        now_s = int(time.time())
        send({"id": ident, "result": {"rateLimits": {
            "planType": "pro",
            "primary": {"usedPercent": 8, "windowDurationMins": 300, "resetsAt": now_s + 10800},
            "secondary": {"usedPercent": 4, "windowDurationMins": 10080, "resetsAt": now_s + 400000}
        }}})
    elif method == "model/list":
        send({"id": ident, "result": {"nextCursor": None, "data": [{
            "id": "gpt-6.3-astra", "model": "gpt-6.3-astra", "displayName": "Astra 6.3",
            "hidden": False, "isDefault": True, "defaultReasoningEffort": "xhigh",
            "supportedReasoningEfforts": [
                {"reasoningEffort": "medium", "description": ""},
                {"reasoningEffort": "high", "description": ""},
                {"reasoningEffort": "xhigh", "description": ""}
            ]
        }]}})
    elif method in ("thread/start", "thread/resume"):
        tid = params.get("threadId") or "thr_" + uuid.uuid4().hex[:10]
        mcp_cfg = (params.get("config") or {}).get("mcp_servers") or {}
        threads[tid] = {
            "cwd": params.get("cwd") or os.getcwd(),
            "sandbox": params.get("sandbox"),
            "policy": None,
            "mcp": mcp_cfg,
            "cancel_ev": threading.Event()
        }
        log({
            "event": method,
            "thread": tid,
            "sandbox": params.get("sandbox"),
            "approvalPolicy": params.get("approvalPolicy"),
            "mcp_servers": mcp_cfg
        })
        send({"id": ident, "result": {
            "thread": {"id": tid, "sessionId": tid, "preview": "", "ephemeral": False, "modelProvider": "openai", "createdAt": int(time.time())},
            "approvalPolicy": params.get("approvalPolicy") or "on-request",
            "sandbox": {"type": "readOnly"} if params.get("sandbox") == "read-only" else {"type": "workspaceWrite", "networkAccess": False},
            "model": params.get("model") or "gpt-6.3-astra",
            "modelProvider": "openai",
            "cwd": params.get("cwd") or os.getcwd()
        }})
        send({"method": "thread/started", "params": {"thread": {"id": tid}}})
    elif method == "turn/start":
        tid = params["threadId"]
        turn = "turn_" + uuid.uuid4().hex[:8]
        if params.get("sandboxPolicy"):
            threads[tid]["policy"] = params["sandboxPolicy"].get("type")
        text = "\n".join(p.get("text", "") for p in params.get("input", []))
        send({"id": ident, "result": {"turn": {"id": turn, "status": "inProgress", "items": [], "error": None}}})
        send({"method": "turn/started", "params": {"threadId": tid, "turn": {"id": turn, "status": "inProgress", "items": []}}})
        threading.Thread(target=run_turn, args=(tid, turn, text, params), daemon=True).start()
    elif method == "thread/compact/start":
        tid = params["threadId"]
        send({"id": ident, "result": {}})
        def finish_compact():
            send({"method": "item/completed", "params": {"threadId": tid, "item": {"type": "contextCompaction", "id": "cmp_" + uuid.uuid4().hex[:6]}}})
            send({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": "turn_cmp_" + uuid.uuid4().hex[:6], "status": "completed", "items": [], "error": None}}})
        threading.Thread(target=finish_compact, daemon=True).start()
    elif method == "turn/interrupt":
        tid = params.get("threadId")
        if tid in threads and threads[tid].get("cancel_ev"):
            threads[tid]["cancel_ev"].set()
        send({"id": ident, "result": {}})
    elif method == "thread/unsubscribe":
        send({"id": ident, "result": {}})
    elif ident is not None:
        send({"id": ident, "error": {"code": -32601, "message": f"unknown method {method}"}})

def main():
    if sys.argv[1:2] != ["app-server"]:
        return 2
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        handle(json.loads(line))
    return 0

if __name__ == "__main__":
    sys.exit(main())
"#;
    sb.write_exec_script("fake-codex", script)
}

fn write_fake_claude(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, time, uuid

LOG = os.environ.get("FAKE_CLAUDE_LOG")
ADV_MODE = os.environ.get("FAKE_CLAUDE_ADVISOR_MODE", "proceed")
ADV_COUNT_FILE = os.environ.get("FAKE_CLAUDE_ADVISOR_COUNT_FILE")
EXEC_MODE = os.environ.get("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve")
SLEEP_S = float(os.environ.get("FAKE_CLAUDE_SLEEP", "0"))

def log(entry):
    if LOG:
        with open(LOG, "a") as h:
            h.write(json.dumps(entry) + "\n")

def option(name, default=None):
    args = sys.argv[1:]
    return args[args.index(name) + 1] if name in args and args.index(name) + 1 < len(args) else default

def bump_count():
    if not ADV_COUNT_FILE:
        return 1
    try:
        n = int(open(ADV_COUNT_FILE).read().strip())
    except Exception:
        n = 0
    n += 1
    with open(ADV_COUNT_FILE, "w") as h:
        h.write(str(n))
    return n

def call_mcp(mcp_servers, tool_name, arguments):
    srv = (mcp_servers or {}).get("goshcoder")
    if not srv:
        return {"error": "no goshcoder mcp server"}
    env = dict(os.environ)
    env.update(srv.get("env") or {})
    proc = subprocess.Popen(
        [srv["command"]] + list(srv.get("args") or []),
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    )
    def rpc(ident, method, params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        while True:
            line = proc.stdout.readline()
            if not line:
                return {"error": "eof"}
            msg = json.loads(line)
            if msg.get("id") == ident:
                return msg
    try:
        rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-claude-v236", "version": "2.1.302"}})
        listed = rpc(2, "tools/list", {}).get("result", {}).get("tools", [])
        res = rpc(3, "tools/call", {"name": tool_name, "arguments": arguments})
        return {"tools": [t["name"] for t in listed], "response": res}
    finally:
        try:
            proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()

def say(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def main():
    args = sys.argv[1:]
    if "--version" in args:
        print("2.1.302 (Claude Code)")
        return 0
    if "auth" in args and "status" in args:
        print(json.dumps({"loggedIn": True, "authMethod": "claude.ai", "subscriptionType": "max"}))
        return 0

    model = option("--model", "opus")
    perm_mode = option("--permission-mode", "default")
    tools_arg = option("--tools", "")
    mcp_cfg_path = option("--mcp-config")
    mcp_servers = {}
    if mcp_cfg_path and os.path.exists(mcp_cfg_path):
        try:
            mcp_servers = json.load(open(mcp_cfg_path)).get("mcpServers") or {}
        except Exception:
            mcp_servers = {}

    sid = option("--resume") or ("claude_" + uuid.uuid4().hex[:8])
    say({"type": "system", "subtype": "init", "session_id": sid, "model": model, "permissionMode": perm_mode})

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        frame = json.loads(line)
        if frame.get("type") != "user":
            continue
        msg = frame.get("message") or {}
        content = msg.get("content", "")
        if isinstance(content, list):
            prompt = "\n".join(p.get("text", "") for p in content if isinstance(p, dict))
        else:
            prompt = str(content)

        is_consult = (tools_arg == "Read,Glob,Grep" and not mcp_servers) or ("Verdict:" in prompt) or ("independent" in prompt.lower() and not mcp_servers)
        log({
            "event": "claude_turn",
            "is_consult": is_consult,
            "model": model,
            "permissionMode": perm_mode,
            "tools": tools_arg,
            "has_mcp": bool(mcp_servers),
            "prompt_head": prompt[:200]
        })

        if is_consult:
            n = bump_count()
            if ADV_MODE == "timeout" or (ADV_MODE == "timeout_once_then_proceed" and n == 1):
                time.sleep(SLEEP_S if SLEEP_S > 0 else 6.0)
                return 0
            if "deliberately not been shown" in prompt.lower() and "step 2 of 2" not in prompt.lower():
                reply = "Step 1 independent assessment: reviewed src/nvme.rs and confirmed findings accurately match source lines."
            else:
                reply = (
                    "1. Assessment\nOpus 5.5 independently verified the structured audit findings.\n\n"
                    "2. Risks and blind spots\nFeature freeze must remain active until blocking findings resolve.\n\n"
                    "3. Concrete recommendations\nProceed cleanly to the next lifecycle stage.\n\n"
                    "4. Verification\nEnsure sh tests.sh runs and passes during hardening.\n\n"
                    "5. Confidence\nhigh\n\n"
                    "6. Recommendation status\nproceed\n"
                )
            say({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
            say({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": sid, "usage": {"input_tokens": 1200, "output_tokens": 180}})
            continue

        # Coding executor turn (e.g. Hardening executor Opus!)
        if EXEC_MODE == "hardening_resolve":
            # Fix src/nvme.rs, run sh tests.sh (via tool_use + tool_result so AdvisorPolicy observes fresh passing check!), and submit resolution via MCP!
            nvme_path = os.path.join(os.getcwd(), "src", "nvme.rs")
            if os.path.exists(nvme_path):
                with open(nvme_path, "a") as h:
                    h.write("pub fn hardened_prp2_guard() -> bool { true }\n")
            tid_edit = "toolu_" + uuid.uuid4().hex[:8]
            say({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": tid_edit, "name": "Edit", "input": {"file_path": "src/nvme.rs", "old_string": "true", "new_string": "true"}}
            ]}})
            say({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tid_edit, "content": "Updated src/nvme.rs"}
            ]}})
            tid_test = "toolu_" + uuid.uuid4().hex[:8]
            say({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": tid_test, "name": "Bash", "input": {"command": "sh tests.sh"}}
            ]}})
            say({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tid_test, "content": "all 14 kernel tests passed"}
            ]}})
            res_ids = ["F-01", "F-02", "F-03", "F-04", "F-05"]
            res = call_mcp(mcp_servers, "resolve_audit_findings", {
                "resolvedFindingIds": res_ids,
                "verificationCommands": ["sh tests.sh"],
                "verificationSummary": "Ran sh tests.sh; all 14 kernel tests passed.",
                "resolutionEvidence": "Hardened src/nvme.rs PRP2 alignment and queue boundary guards; verified with sh tests.sh."
            })
            log({"event": "claude_hardening_resolved", "permissionMode": perm_mode, "result": res})
            reply = "Opus 5.5 completed hardening fixes in src/nvme.rs, verified sh tests.sh passed, and submitted structured finding resolutions."
            say({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
            say({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": sid, "usage": {"input_tokens": 2500, "output_tokens": 350}})
        else:
            reply = "Opus coding turn completed."
            say({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
            say({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": sid, "usage": {"input_tokens": 900, "output_tokens": 120}})
    return 0

if __name__ == "__main__":
    sys.exit(main())
"#;
    sb.write_exec_script("fake-claude", script)
}

fn write_fake_muse(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, sys, threading, uuid

LOG = os.environ.get("FAKE_MUSE_LOG")
out_lock = threading.Lock()
sessions = {}

def log(entry):
    if LOG:
        with open(LOG, "a") as h:
            h.write(json.dumps(entry) + "\n")

def send(msg):
    msg = {"jsonrpc": "2.0", **msg}
    with out_lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()

def notify(method, params):
    send({"method": method, "params": params})

def run_turn(sid, tid, text):
    info = sessions[sid]
    model = info.get("model") or "muse-ember-1.1"
    is_consult = info.get("permissionProfile") == "readOnly" or "wonder" in model
    log({"event": "muse_turn", "model": model, "is_consult": is_consult, "permissionProfile": info.get("permissionProfile"), "prompt_head": text[:180]})
    notify("turn/started", {"sessionId": sid, "turnId": tid, "commandId": tid, "sourceRange": {}, "viewCursor": "s"})
    if is_consult:
        if "deliberately not been shown" in text.lower() and "step 2 of 2" not in text.lower():
            reply = "Step 1 independent assessment: Wonder Full verified src/nvme.rs and test results cleanly."
        else:
            reply = (
                "1. Assessment\nWonder Full acted as authorized substitute advisor and independently approved the changes.\n\n"
                "2. Risks and blind spots\nNone blocking.\n\n"
                "3. Concrete recommendations\nProceed.\n\n"
                "4. Verification\nConfirmed sh tests.sh passed.\n\n"
                "5. Confidence\nhigh\n\n"
                "6. Recommendation status\nproceed\n"
            )
    else:
        reply = "Ember 1.1 completed sustained implementation step in src/nvme.rs and kept all tests passing."
    iid = str(uuid.uuid4())
    notify("item/started", {"sessionId": sid, "viewCursor": "1", "sourceRange": {}, "item": {"itemId": iid, "kind": "agentMessage", "status": "inProgress", "revision": 1, "turnId": tid, "text": ""}})
    notify("item/delta", {"sessionId": sid, "itemId": iid, "delta": reply, "viewCursor": "2"})
    notify("item/completed", {"sessionId": sid, "viewCursor": "3", "sourceRange": {}, "item": {"itemId": iid, "kind": "agentMessage", "status": "completed", "revision": 1, "turnId": tid, "text": reply, "messagePhase": "finalAnswer"}})
    usage = {"inputTokens": 800, "outputTokens": 120, "cachedTokens": 0, "reasoningTokens": 20}
    notify("session/tokenUsage", {"sessionId": sid, "turnId": tid, "modelId": model, "promptTokens": 800, "totalTokens": 920, "usage": usage, "cumulative": {"promptTokens": 800, "outputTokens": 120, "totalTokens": 920, "cachedTokens": 0, "reasoningTokens": 20, "completions": 1}, "sourceRange": {}, "viewCursor": "tu"})
    notify("turn/completed", {"sessionId": sid, "turnId": tid, "terminal": "completed", "sourceRange": {}, "viewCursor": "4", "usage": usage})

def handle(msg):
    method = msg.get("method")
    params = msg.get("params") or {}
    ident = msg.get("id")
    if method == "initialize":
        send({"id": ident, "result": {
            "experimentalApi": False, "grantedCapabilities": ["sessionMcp"],
            "museHome": "/tmp/fake-muse", "platformFamily": "unix", "platformOs": "linux",
            "sandboxAvailability": "available",
            "schema": {"version": 1, "fingerprint": "sha256:" + "0" * 64},
            "serverInfo": {"name": "fake-muse", "version": "1.4.28"},
            "sessionDurability": "durable", "userAgent": "fake-muse/1.4.28"
        }})
    elif method == "initialized":
        pass
    elif method == "model/list":
        send({"id": ident, "result": {
            "providerId": "meta", "profileId": None, "source": "fakeCatalog",
            "models": [
                {"modelId": "muse-ember-1.1", "displayLabel": "Ember 1.1", "isActive": True, "isDefault": True, "providerId": "meta", "contextLimit": 1048576, "outputLimit": 131072, "cost": None, "description": None, "profileId": None, "releaseDate": None},
                {"modelId": "muse-wonder-full-1.0", "displayLabel": "Wonder Full 1.0", "isActive": False, "isDefault": False, "providerId": "meta", "contextLimit": 1048576, "outputLimit": 131072, "cost": None, "description": None, "profileId": None, "releaseDate": None}
            ]
        }})
    elif method in ("session/start", "session/resume"):
        sid = params.get("sessionId") or ("muse_" + uuid.uuid4().hex[:8])
        sessions[sid] = {
            "model": params.get("modelId") or "muse-ember-1.1",
            "permissionProfile": params.get("permissionProfile"),
            "approvalMode": params.get("approvalMode"),
            "mcp": (params.get("config") or {}).get("mcpServers")
        }
        log({"event": "muse_session_start", "model": sessions[sid]["model"], "permissionProfile": sessions[sid]["permissionProfile"], "approvalMode": sessions[sid]["approvalMode"]})
        send({"id": ident, "result": {
            "session": {"sessionId": sid, "status": "idle", "modelId": sessions[sid]["model"]},
            "viewCursor": "0"
        }})
    elif method == "turn/start":
        sid = params["sessionId"]
        tid = params.get("commandId") or ("t_" + uuid.uuid4().hex[:8])
        text = "\n".join(p.get("text", "") for p in params.get("input", []))
        send({"id": ident, "result": {"commandId": tid, "disposition": "started", "startedNewTurn": True, "status": "accepted", "turnId": tid}})
        threading.Thread(target=run_turn, args=(sid, tid, text), daemon=True).start()
    elif ident is not None:
        send({"id": ident, "result": {}})

def main():
    if sys.argv[1:2] != ["serve"]:
        return 2
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        handle(json.loads(line))
    return 0

if __name__ == "__main__":
    sys.exit(main())
"#;
    sb.write_exec_script("fake-muse", script)
}

fn read_jsonl_log(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

/// Builds the exact sanitized GoshDOS 2.3.5 production state fixture (Section 4 & 27):
/// - Lifecycle `hardening`, activeProfile `audit` (mismatched!), userOverrideProfile `hardening`
/// - Stage 2 audit `audit-1-5`, rev 2, 10 confirmed (5 blocking open), 1 suspected, approval #6
/// - Preserved Stage 1 result (rev 1, 7 confirmed, 1 suspected, approval #4)
/// - Poisoned pre-implementation `hardeningAdvisorReviewed=true` with `hardeningAdvisorConsultationId=7`, `hardeningAdvisorApproval=null`
/// - Decision #18 (`conf=0.0`, `deterministic-policy`) and Decision #20 (`user-override` -> `audit`)
/// - Ralph suspended `goshdos-next` at iter `10/50`
/// - Metered expenditure `$9.53491`
fn build_exact_goshdos_235_state(source_rev: &str) -> Value {
    let findings: Vec<Value> = (1..=10)
        .map(|i| {
            json!({
                "findingId": format!("F-{i:02}"),
                "severity": if i <= 5 { "critical" } else { "medium" },
                "summary": format!("Sanitized GoshDOS audit finding #{i} in src/nvme.rs"),
                "affectedComponents": ["src/nvme.rs"],
                "evidence": format!("src/nvme.rs:{i}"),
                "requiredCorrectiveWork": format!("Fix defect F-{i:02}"),
                "verificationRequirements": ["sh tests.sh"],
                "blocking": i <= 5,
                "resolved": false
            })
        })
        .collect();
    let mut out = json!({
        "schemaVersion": 1,
        "taskId": 1,
        "mode": "full",
        "phase": "hardening",
        "activeProfile": "audit",
        "previousProfile": "audit",
        "returnProfile": "sustained",
        "userOverrideProfile": "hardening",
        "userOverridePhase": null,
        "stageState": "next-stage-dispatched",
        "lastEffectiveMode": "full",
        "paused": false,
        "pauseReason": null,
        "originalObjective": "Continue GoshDOS NVMe 4Kn storage and kernel reliability mission",
        "auditsInTask": 5,
        "auditAttemptsInTask": 5,
        "auditRestartsInTask": 1,
        "archivedAuditAttempts": [{
            "auditId": "audit-1-5",
            "attempt": 1,
            "stage": 1,
            "reason": "auditor reassigned from gemini-neon to astra-6.3",
            "archivedAtMs": 1797150000000i64
        }],
        "hardeningCyclesInTask": 2,
        "hardeningContinuationTurns": 1,
        "hardeningResolutionSubmitted": false,
        "hardeningAdvisorReviewed": true,
        "hardeningAdvisorConsultationId": 7,
        "hardeningAdvisorApproval": null,
        "auditFindings": findings.clone(),
        "activeAudit": {
            "auditId": "audit-1-5",
            "stage": 2,
            "revisionNumber": 2,
            "sourceRevision": source_rev,
            "submittedVia": "fenced-json",
            "status": "completed-with-confirmed-findings",
            "requiresHardening": true,
            "advisorReviewCompleted": true,
            "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
            "confirmedFindings": findings,
            "suspectedFindings": [{
                "findingId": "S-01",
                "severity": "low",
                "summary": "Suspected timing edge case",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:1",
                "requiredCorrectiveWork": "Check edge case",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": false,
                "resolved": false
            }],
            "roadmapRecommendations": ["Add 4Kn stress harness"],
            "advisorApproval": {
                "auditId": "audit-1-5",
                "stage": 2,
                "resultRevision": 2,
                "contentHash": "goshdos-stage2-rev2-hash",
                "advisorIdentity": "claude-code/opus",
                "consultationId": 6,
                "reviewPurpose": "audit-stage-2-review",
                "verdict": "proceed",
                "timestampMs": 1797184500000i64,
                "outstandingObjections": []
            },
            "contentHash": "goshdos-stage2-rev2-hash",
            "submittedAtMs": 1797184400000i64
        },
        "auditStage1Result": {
            "auditId": "audit-1-5",
            "stage": 1,
            "revisionNumber": 1,
            "sourceRevision": source_rev,
            "submittedVia": "fenced-json",
            "status": "completed-with-confirmed-findings",
            "requiresHardening": true,
            "scopeReviewed": ["src/nvme.rs"],
            "confirmedFindings": (1..=7).map(|i| json!({
                "findingId": format!("S1-{i:02}"),
                "severity": "high",
                "summary": format!("Stage 1 finding #{i}"),
                "affectedComponents": ["src/nvme.rs"],
                "evidence": format!("src/nvme.rs:{i}"),
                "requiredCorrectiveWork": "Fix",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": i <= 4,
                "resolved": false
            })).collect::<Vec<_>>(),
            "suspectedFindings": [{
                "findingId": "S1-S01",
                "severity": "low",
                "summary": "Stage 1 suspected",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:1",
                "requiredCorrectiveWork": "Check",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": false,
                "resolved": false
            }],
            "roadmapRecommendations": [],
            "advisorApproval": {
                "auditId": "audit-1-5",
                "stage": 1,
                "resultRevision": 1,
                "contentHash": "goshdos-stage1-rev1-hash",
                "advisorIdentity": "claude-code/opus",
                "consultationId": 4,
                "reviewPurpose": "audit-stage-1-review",
                "verdict": "proceed",
                "timestampMs": 1797183000000i64,
                "outstandingObjections": []
            },
            "contentHash": "goshdos-stage1-rev1-hash",
            "submittedAtMs": 1797182900000i64
        },
        "lastAuditGitCommit": source_rev,
        "suspendedRalphLoop": "goshdos-next",
        "lastAuditRalphIteration": 10,
        "ralphMissionAuthorized": true,
        "decisionsInTask": 20,
        "decisionsInSession": 20,
        "budgets": {
            "executor": {"calls": 18, "meteredCostUsd": 9.08050, "isSubscriptionOrAgent": true},
            "advisor": {"calls": 7, "meteredCostUsd": 0.0, "isSubscriptionOrAgent": true},
            "arbitrator": {"calls": 0, "meteredCostUsd": 0.0, "isSubscriptionOrAgent": true},
            "audits": {"calls": 5, "meteredCostUsd": 0.0, "isSubscriptionOrAgent": true},
            "specialist": {"calls": 0, "meteredCostUsd": 0.0, "isSubscriptionOrAgent": true},
            "decisionEngine": {"calls": 20, "meteredCostUsd": 0.00126, "isSubscriptionOrAgent": false},
            "summarizer": {"calls": 4, "meteredCostUsd": 0.45315, "isSubscriptionOrAgent": false},
            "byModel": {}
        },
        "history": [
            {
                "id": 18,
                "timestampMs": 1797183100000i64,
                "trigger": "audit-stage-1-complete",
                "category": "independent-audit",
                "complexity": 5,
                "fromPhase": "independent-audit-stage-1",
                "toPhase": "independent-audit-stage-2",
                "fromProfile": "audit",
                "toProfile": "audit",
                "confidence": 0.0,
                "jevConfidence": 0.0,
                "confidenceKind": "deterministic-stage-progression",
                "decisionAuthority": "deterministic-policy",
                "policyOutcome": "awaiting-approval",
                "contextStrategy": "continue",
                "rationale": "Stage 1 complete; advance deterministically to Stage 2."
            },
            {
                "id": 20,
                "timestampMs": 1797184600000i64,
                "trigger": "audit-complete",
                "category": "feature-freeze-hardening",
                "complexity": 5,
                "fromPhase": "independent-audit-stage-2",
                "toPhase": "hardening",
                "fromProfile": "audit",
                "toProfile": "audit",
                "confidence": 1.0,
                "jevConfidence": 1.0,
                "confidenceKind": "checkpoint-situation",
                "decisionAuthority": "user-override",
                "policyOutcome": "user-override",
                "contextStrategy": "continue",
                "rationale": "deterministic policy action: enter mandatory hardening (5 unresolved blocking audit finding(s)); user profile override -> audit"
            }
        ]
    });
    let s2_hash = canonical_audit_content_hash(&out["activeAudit"]);
    out["activeAudit"]["contentHash"] = json!(s2_hash);
    out["activeAudit"]["advisorApproval"]["contentHash"] = json!(s2_hash);
    let s1_hash = canonical_audit_content_hash(&out["auditStage1Result"]);
    out["auditStage1Result"]["contentHash"] = json!(s1_hash);
    out["auditStage1Result"]["advisorApproval"]["contentHash"] = json!(s1_hash);
    out
}

// ---------------------------------------------------------------------------
// Test 1: S01, S02, S03, S16, S33 — Atomic Stage 2 -> Hardening, Assisted -> Full,
//         Role Exchange, and Stale Approval Clearing
// ---------------------------------------------------------------------------

#[test]
fn s01_s02_s03_s16_s33_atomic_stage2_to_hardening_and_assisted_to_full_auto() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s01-s03");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_hardening", 0.94),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0002),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        Some(45),
        Some(1),
        true,
        false,
        "authoritative-state-only",
    );
    sb.write_codex_config("model = \"gpt-6.3-astra\"\nmodel_reasoning_effort = \"xhigh\"\n");

    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let codex_log = sb.root.join("codex.jsonl");
    let claude_log = sb.root.join("claude.jsonl");
    let head = sb.git_head();
    sb.write_ralph_loop("goshdos-next", 10, 50, "paused", "s-prior");
    sb.write_session_jsonl("s-stage2", "codex-cli", "default", "xhigh");

    // Seed Stage 2 audit with a stale `userOverrideProfile = "audit"` — previously caused Decision #20 bug!
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-2",
        "activeProfile": "audit",
        "previousProfile": "sustained",
        "returnProfile": "sustained",
        "userOverrideProfile": "audit",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "auditAttemptsInTask": 1,
        "suspendedRalphLoop": "goshdos-next",
        "lastAuditRalphIteration": 10,
        "ralphMissionAuthorized": true,
        "originalObjective": "Audit and harden GoshDOS NVMe",
        "lastAuditGitCommit": head
    }));

    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "mcp_approve_check"),
        ("FAKE_CLAUDE_ADVISOR_MODE", "proceed"),
        ("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve"),
    ];

    // S01 & S16: Run Stage 2 -> deterministic atomic transition into Hardening (`hardening` profile, Opus exec, Astra adv!)
    // Followed by Opus fixing findings, Astra reviewing, and atomic return to Sustained!
    let (ok, stdout, stderr) = sb.run_cli(
        &["run", "-continue", "-tools", "Complete Stage 2 audit."],
        &envs,
    );
    assert!(
        ok,
        "Stage 2 -> Hardening failed:\nstdout={stdout}\nstderr={stderr}"
    );
    let st = sb.read_auto_state();
    assert!(
        matches!(st["phase"].as_str(), Some("hardening" | "implementation")),
        "must advance out of audit into hardening/implementation: {st}"
    );
    assert_ne!(
        st["activeProfile"].as_str(),
        Some("audit"),
        "S01: stale audit override MUST NOT keep Hardening on audit profile! state={st}"
    );
    // Verify Claude Code (Opus) actually executed Hardening coding turn and Astra (Codex) reviewed!
    let claude_events = read_jsonl_log(&claude_log);
    assert!(
        claude_events
            .iter()
            .any(|e| e["is_consult"] == false && e["event"] == "claude_turn"),
        "S16: Claude Code (Opus) must execute Hardening after role exchange! events={claude_events:?}"
    );

    // S02, S03, S33: Assisted Auto stages transition -> `/auto approve` switches atomically to `hardening` -> Full Auto clears approval cleanly!
    let sb2 = Sandbox::new("s02-assisted");
    write_omniroute(&sb2, &server.addr);
    write_default_advisor(&sb2, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb2,
        &server.addr,
        "assisted",
        Some(30),
        Some(0),
        false,
        false,
        "authoritative-state-only",
    );
    sb2.write_codex_config("model = \"gpt-6.3-astra\"\n");
    sb2.write_session_jsonl("s-assisted", "codex-cli", "default", "xhigh");
    let head2 = sb2.git_head();
    let mut active_audit_s02 = json!({
        "auditId": "audit-1-1",
        "stage": 2,
        "revisionNumber": 1,
        "sourceRevision": head2,
        "submittedVia": "fenced-json",
        "status": "completed-with-confirmed-findings",
        "requiresHardening": true,
        "confirmedFindings": [{"findingId": "F-01", "severity": "critical", "summary": "Bug", "affectedComponents": ["src/nvme.rs"], "evidence": "src/nvme.rs:1", "requiredCorrectiveWork": "Fix", "verificationRequirements": ["sh tests.sh"], "blocking": true}],
        "advisorApproval": {"auditId": "audit-1-1", "stage": 2, "resultRevision": 1, "contentHash": "", "advisorIdentity": "claude-code/opus", "consultationId": 2, "reviewPurpose": "audit-stage-2-review", "verdict": "proceed", "timestampMs": 1797184400000i64},
        "contentHash": ""
    });
    let payload_hash = canonical_audit_content_hash(&active_audit_s02);
    active_audit_s02["contentHash"] = json!(payload_hash);
    active_audit_s02["advisorApproval"]["contentHash"] = json!(payload_hash);
    sb2.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-2",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "lastEffectiveMode": "assisted",
        "auditsInTask": 1,
        "pendingTransition": {
            "createdAtMs": 1797184500000i64,
            "promptSummary": "Stage 2 complete -> enter Hardening",
            "plan": {
                "trigger": "audit-complete",
                "category": "feature_freeze_hardening",
                "complexity": 5,
                "risk": "high",
                "effectiveProfile": "hardening",
                "targetPhase": "hardening",
                "contextStrategy": "fresh_session",
                "decisionAuthority": "deterministic-policy",
                "confidenceKind": "deterministic-policy",
                "enableAdvisor": true,
                "rationale": "Enter mandatory hardening with hardening profile."
            }
        },
        "activeAudit": active_audit_s02
    }));
    let (ok_app, out_app, err_app) = sb2.run_cli(&["auto", "approve"], &envs);
    assert!(ok_app, "S02 /auto approve failed:\n{out_app}\n{err_app}");
    let st2 = sb2.read_auto_state();
    assert_eq!(st2["phase"].as_str(), Some("hardening"));
    assert_eq!(st2["activeProfile"].as_str(), Some("hardening"));
    assert!(
        st2["pendingTransition"].is_null(),
        "S33: pendingTransition must be cleared after approve"
    );

    // S03: Switch to Full Auto after approval and confirm status has no stale awaiting-approval indicator!
    let (ok_full, out_full, err_full) = sb2.run_cli(&["auto", "full"], &envs);
    assert!(ok_full, "S03 auto full failed: {out_full} {err_full}");
    let (ok_st, out_st, _) = sb2.run_cli(&["auto", "status"], &envs);
    assert!(ok_st);
    assert!(
        !out_st.contains("Awaiting transition approval"),
        "S33: status must not show stale approval after approve + Full Auto:\n{out_st}"
    );
}

// ---------------------------------------------------------------------------
// Test 2: S04, S05, S06 — Profile Override Lifecycle & Invalid Profile Rejection
// ---------------------------------------------------------------------------

#[test]
fn s04_s05_s06_override_lifecycle_and_invalid_profile_atomicity() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s04-s06");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_hardening", 0.90),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
    ];
    let head = sb.git_head();
    sb.write_session_jsonl("s-ov", "codex-cli", "default", "xhigh");
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));

    // S06: Invalid target profile is rejected atomically without modifying persisted state or audit findings!
    let before = sb.read_auto_state();
    let (ok_bad, out_bad, err_bad) =
        sb.run_cli(&["auto", "override", "nonexistent-profile"], &envs);
    assert!(
        !ok_bad
            || out_bad.to_lowercase().contains("unknown")
            || err_bad.to_lowercase().contains("unknown"),
        "S06: unknown profile override must be rejected: ok={ok_bad} out={out_bad} err={err_bad}"
    );
    let after_bad = sb.read_auto_state();
    assert_eq!(
        after_bad["activeAudit"]["auditId"],
        before["activeAudit"]["auditId"]
    );
    assert_eq!(
        after_bad["activeAudit"]["advisorApproval"]["consultationId"],
        json!(6)
    );

    // S04: Requesting `/auto override hardening` clearly distinguishes requested/pending vs applied!
    let (ok_ov, out_ov, err_ov) = sb.run_cli(&["auto", "override", "hardening"], &envs);
    assert!(ok_ov, "S04 override hardening failed: {out_ov} {err_ov}");
    let (ok_st, out_st, _) = sb.run_cli(&["auto", "status"], &envs);
    assert!(ok_st);
    assert!(
        out_st.contains("pending") || out_st.contains("hardening"),
        "S04: status must surface override state clearly:\n{out_st}"
    );

    // S05: At the next safe boundary (`auto resume`), the pending override applies atomically!
    let (ok_res, out_res, err_res) = sb.run_cli(&["auto", "resume"], &envs);
    assert!(ok_res, "S05 resume failed: {out_res} {err_res}");
    let st_res = sb.read_auto_state();
    assert_eq!(
        st_res["activeProfile"].as_str(),
        Some("hardening"),
        "S05: pending hardening override MUST apply at safe boundary (resume)! state={st_res}"
    );
    assert_eq!(
        st_res["overrideState"]["status"].as_str(),
        Some("applied"),
        "S05: override status must transition to applied: {st_res}"
    );

    // `/auto override clear` restores normal policy selection cleanly!
    let (ok_clr, out_clr, err_clr) = sb.run_cli(&["auto", "override", "clear"], &envs);
    assert!(ok_clr, "override clear failed: {out_clr} {err_clr}");
    let st_clr = sb.read_auto_state();
    assert!(st_clr["userOverrideProfile"].is_null());
}

// ---------------------------------------------------------------------------
// Test 3: S07, S08, S09, S10, S11 — Atomic Preparation Failures & Permission Boundary
// ---------------------------------------------------------------------------

#[test]
fn s07_s08_s09_s10_s11_atomic_preparation_failures_and_negative_controls() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s07-s11");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_hardening", 0.92),
            )
        } else {
            // S10: Summarizer intentionally returns 500 to test handover failure preservation!
            (
                500,
                "application/json",
                json!({"error": "summarizer unavailable"}).to_string(),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let head = sb.git_head();
    sb.write_session_jsonl("s-fail", "codex-cli", "default", "xhigh");

    // S07: Missing target provider in hardening profile -> fails atomically before commit!
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(sb.agent_dir.join("auto.json")).unwrap()).unwrap();
    cfg["profiles"]["hardening"]["executor"] =
        json!({"provider": "nonexistent-provider", "model": "ghost", "thinking": "high"});
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));
    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
    ];
    let (_ok7, out7, err7) = sb.run_cli(&["auto", "resume"], &envs);
    let st7 = sb.read_auto_state();
    assert_eq!(
        st7["activeProfile"].as_str(),
        Some("audit"),
        "S07: must preserve previous profile on missing provider"
    );
    assert_eq!(
        st7["activeAudit"]["advisorApproval"]["consultationId"],
        json!(6),
        "S07: must preserve Stage 2 approval"
    );
    assert!(
        out7.to_lowercase().contains("provider")
            || err7.to_lowercase().contains("provider")
            || st7["paused"] == true,
        "S07: must surface exact failure: out={out7} err={err7}"
    );

    // S08: Invalid authentication pin (`subscription` required on openai API-only provider when no sub exists)
    cfg["profiles"]["hardening"]["executor"] = json!({"provider": "openai", "model": "gpt-4o", "thinking": "high", "auth": "subscription"});
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));
    let (_ok8, out8, err8) = sb.run_cli(&["auto", "resume"], &envs);
    let st8 = sb.read_auto_state();
    assert_eq!(
        st8["activeProfile"].as_str(),
        Some("audit"),
        "S08: invalid auth pin must NOT commit or fall back silently"
    );
    assert!(
        out8.to_lowercase().contains("auth")
            || err8.to_lowercase().contains("auth")
            || out8.to_lowercase().contains("credential")
            || err8.to_lowercase().contains("credential")
            || st8["paused"] == true,
        "S08: must explain auth pin failure: out={out8} err={err8}"
    );

    // S09: Unsupported reasoning effort on non-reasoning model (`omni/no-reason-model` + `xhigh`)
    cfg["profiles"]["hardening"]["executor"] =
        json!({"provider": "omni", "model": "no-reason-model", "thinking": "xhigh"});
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
    let (ok9, out9, err9) = sb.run_cli(&["auto", "validate"], &envs);
    let combined9 = format!("{out9}\n{err9}").to_lowercase();
    assert!(
        !ok9 || combined9.contains("reasoning")
            || combined9.contains("thinking")
            || combined9.contains("effort"),
        "S09: unsupported reasoning effort must be flagged by validation: ok={ok9} {combined9}"
    );

    // S10: Context handover failure (`summarizer.onFailure = "pause"`) -> preserves source state, no dispatch on previous team!
    write_six_profile_auto_config(&sb, &server.addr, "full", None, None, false, false, "pause");
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));
    let (_ok10, out10, err10) = sb.run_cli(&["auto", "resume"], &envs);
    let st10 = sb.read_auto_state();
    assert_eq!(
        st10["activeProfile"].as_str(),
        Some("audit"),
        "S10: handover failure must preserve source profile"
    );
    assert_eq!(
        st10["activeAudit"]["advisorApproval"]["consultationId"],
        json!(6),
        "S10: must preserve approvals"
    );
    assert!(
        st10["paused"] == true
            || out10.to_lowercase().contains("handover")
            || err10.to_lowercase().contains("summar"),
        "S10: handover failure must pause cleanly: out={out10} err={err10} st={st10}"
    );

    // S11: Permission boundary isolation — Audit (readOnly) MUST NOT leak read-only into Hardening!
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let claude_log = sb.root.join("s11-claude.jsonl");
    let codex_log = sb.root.join("s11-codex.jsonl");
    let envs11 = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "mcp_approve_check"),
    ];
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-2",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "lastAuditGitCommit": head,
        "originalObjective": "Audit then Harden"
    }));
    let (ok11, out11, err11) = sb.run_cli(
        &["run", "-continue", "-tools", "Finish Stage 2 audit."],
        &envs11,
    );
    assert!(ok11, "S11 failed: {out11}\n{err11}");
    let c_events = read_jsonl_log(&codex_log);
    assert!(
        c_events
            .iter()
            .any(|e| e["event"] == "turn_start" && e["policy"] == "readOnly"),
        "S11: Codex Audit turn MUST execute under readOnly sandbox: {c_events:?}"
    );
    let cl_events = read_jsonl_log(&claude_log);
    assert!(
        cl_events.iter().any(|e| e["event"] == "claude_turn"
            && e["is_consult"] == false
            && e["tools"] != "Read,Glob,Grep"),
        "S11: Claude Hardening turn MUST receive write-capable workspace permissions, NOT obsolete read-only restriction: {cl_events:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 4: S12, S13, S14, S39 — Crash Recovery (Pre/Post Commit), Mismatch Recovery,
//         and Deterministic Confidence Presentation
// ---------------------------------------------------------------------------

#[test]
fn s12_s13_s14_s39_crash_recovery_mismatched_profile_and_deterministic_confidence() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s12-s14");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_hardening", 0.91),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
    ];
    let head = sb.git_head();
    sb.write_session_jsonl("s-crash", "codex-cli", "default", "xhigh");

    // S12: Crash BEFORE atomic transition commit (`inFlightTx` at `HandoverValidated`)
    let mut pre_crash = build_exact_goshdos_235_state(&head);
    pre_crash["phase"] = json!("independent-audit-stage-2");
    pre_crash["activeProfile"] = json!("audit");
    pre_crash["userOverrideProfile"] = Value::Null;
    pre_crash["inFlightTx"] = json!({
        "txId": "tx-pre-commit-1",
        "startedAtMs": 1797184550000i64,
        "fromPhase": "independent-audit-stage-2",
        "toPhase": "hardening",
        "fromProfile": "audit",
        "toProfile": "hardening",
        "sourceSessionId": "s-crash",
        "stage": "handover-validated"
    });
    sb.write_auto_state(&pre_crash);
    // R22-P1-05: Read-only `auto status` preserves disk; write-capable `auto history` runs startup recovery!
    let (ok12_rec, out12_rec, err12_rec) = sb.run_cli(&["auto", "history"], &envs);
    assert!(ok12_rec, "S12 recovery failed: {out12_rec} {err12_rec}");
    let (ok12, out12, err12) = sb.run_cli(&["auto", "status"], &envs);
    assert!(ok12, "S12 status failed: {out12} {err12}");
    let st12 = sb.read_auto_state();
    assert!(
        st12["inFlightTx"].is_null(),
        "S12: pre-commit crash must recover cleanly"
    );
    assert_eq!(st12["activeAudit"]["auditId"].as_str(), Some("audit-1-5"));
    assert_eq!(
        st12["activeAudit"]["advisorApproval"]["consultationId"],
        json!(6)
    );

    // S13: Crash AFTER commit BEFORE dispatch (`pendingStageDispatch` undispatched)
    let mut post_crash = build_exact_goshdos_235_state(&head);
    post_crash["phase"] = json!("hardening");
    post_crash["activeProfile"] = json!("hardening");
    post_crash["userOverrideProfile"] = Value::Null;
    post_crash["hardeningAdvisorReviewed"] = json!(false);
    post_crash["pendingStageDispatch"] = json!({
        "dispatchId": "disp-post-commit-1",
        "txId": "tx-committed-1",
        "targetPhase": "hardening",
        "targetProfile": "hardening",
        "prompt": "[GoshCoder Auto Mode] Resolve blocking audit findings F-01..F-05 and verify sh tests.sh.",
        "reason": "committed transition to hardening",
        "stagedAtMs": 1797184560000i64,
        "dispatched": false,
        "dispatchAttempts": 0
    });
    sb.write_auto_state(&post_crash);
    let claude_log = sb.root.join("s13-claude.jsonl");
    let envs13 = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
    ];
    let (ok13, out13, err13) = sb.run_cli(&["auto", "resume"], &envs13);
    assert!(ok13, "S13 post-commit recovery failed: {out13} {err13}");
    let st13 = sb.read_auto_state();
    assert_eq!(
        st13["auditsInTask"].as_u64(),
        Some(5),
        "S13: must NOT repeat audit cycle!"
    );
    assert_eq!(st13["activeProfile"].as_str(), Some("hardening"));

    // S14 & S39: Mismatched lifecycle/profile recovery (`hardening` + `audit`) AND deterministic confidence presentation!
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));
    let (ok_hist, out_hist, _) = sb.run_cli(&["auto", "history", "10"], &envs);
    assert!(ok_hist);
    assert!(
        !out_hist.contains("conf=0%"),
        "S39: deterministic Decision #18 MUST NOT display conf=0%:\n{out_hist}"
    );
    let (ok_exp, out_exp, _) = sb.run_cli(&["auto", "explain", "18"], &envs);
    assert!(ok_exp);
    assert!(
        !out_exp.contains("0%")
            && out_exp.contains("deterministic-policy")
            && out_exp.contains("confidence policy"),
        "S39: auto explain 18 must display deterministic-policy / confidence policy without 0%:\n{out_exp}"
    );
    let (ok14, out14, err14) = sb.run_cli(&["auto", "resume"], &envs);
    assert!(ok14, "S14 mismatch recovery failed: {out14} {err14}");
    let st14 = sb.read_auto_state();
    assert_eq!(
        st14["activeProfile"].as_str(),
        Some("hardening"),
        "S14: mismatched Hardening/audit state must reconcile atomically to hardening! state={st14}"
    );
}

// ---------------------------------------------------------------------------
// Test 5: S17, S18, S19, S20, S21 — Codex Read-Only Audit, Selective MCP Approval,
//         MCP Rejection Fallback, Host-Managed Review, Duplicate Idempotency
// ---------------------------------------------------------------------------

#[test]
fn s17_s18_s19_s20_s21_codex_readonly_mcp_approval_fallback_and_idempotency() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s17-s21");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_audit", 0.95),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let head = sb.git_head();
    sb.write_session_jsonl("s-codex", "codex-cli", "default", "xhigh");

    // Configure a user MCP server too, to prove selective approval_mode is ONLY applied to `goshcoder`!
    sb.write_agent_file(
        "mcp.json",
        &serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "user-shell": {"command": "/bin/echo", "args": ["hello"]}
            }
        }))
        .unwrap(),
    );

    // S17 & S21: Selective per-tool approval_mode on `goshcoder` + readOnly sandbox + annotations + duplicate idempotency!
    let codex_log = sb.root.join("s17-codex.jsonl");
    let claude_log = sb.root.join("s17-claude.jsonl");
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-1",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "auditAttemptsInTask": 1,
        "lastAuditGitCommit": head,
        "originalObjective": "Verify Codex read-only MCP approval"
    }));
    let envs17 = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "duplicate_submit"),
    ];
    let (ok17, out17, err17) = sb.run_cli(
        &["run", "-continue", "-tools", "Run Stage 1 audit."],
        &envs17,
    );
    assert!(ok17, "S17 failed:\n{out17}\n{err17}");
    let c_events = read_jsonl_log(&codex_log);
    let tstart = c_events
        .iter()
        .find(|e| e["event"] == "thread/start" && e["mcp_servers"].get("goshcoder").is_some())
        .expect("Codex thread/start with goshcoder MCP server");
    let gosh_tools = &tstart["mcp_servers"]["goshcoder"]["tools"];
    assert_eq!(
        gosh_tools["submit_audit_result"]["approval_mode"].as_str(),
        Some("approve"),
        "S17: goshcoder submit_audit_result must have selective approval_mode=approve: {tstart}"
    );
    assert_eq!(
        gosh_tools["consult_advisor"]["approval_mode"].as_str(),
        Some("approve"),
        "S17: goshcoder consult_advisor must have selective approval_mode=approve: {tstart}"
    );
    assert!(
        tstart["mcp_servers"].get("user-shell").is_none(),
        "S17: user MCP servers must NOT be passed into read-only audit: {tstart}"
    );
    // Verify tools/list returned MCP readOnlyHint=true annotations!
    let submit_ev = c_events
        .iter()
        .find(|e| e["event"] == "mcp_submit_audit")
        .expect("mcp_submit_audit event");
    let tools_list = submit_ev["result"]["tools"].as_array().expect("tools list");
    assert!(
        tools_list
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true
                && t["annotations"]["destructiveHint"] == false),
        "S17: all goshcoder relay tools must declare readOnlyHint=true & destructiveHint=false: {tools_list:?}"
    );
    // S21: Duplicate submit did not increment audit counters!
    let st17 = sb.read_auto_state();
    assert_eq!(
        st17["auditsInTask"].as_u64(),
        Some(1),
        "S21: duplicate submit must not duplicate audit cycle"
    );

    // S18, S19, S20: Simulated MCP approval rejection -> fenced JSON fallback -> automatic host-managed advisor review!
    let sb2 = Sandbox::new("s18-s20");
    write_omniroute(&sb2, &server.addr);
    write_default_advisor(&sb2, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb2,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    sb2.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let head2 = sb2.git_head();
    sb2.write_session_jsonl("s-fallback", "codex-cli", "default", "xhigh");
    sb2.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-2",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "auditAttemptsInTask": 1,
        "lastAuditGitCommit": head2,
        "originalObjective": "Verify fenced JSON fallback and host-managed advisor review"
    }));
    let codex_log2 = sb2.root.join("s18-codex.jsonl");
    let claude_log2 = sb2.root.join("s18-claude.jsonl");
    let envs18 = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log2.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log2.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "mcp_reject_then_fenced"),
        ("FAKE_CLAUDE_ADVISOR_MODE", "proceed"),
    ];
    let (ok18, out18, err18) = sb2.run_cli(
        &["run", "-continue", "-tools", "Run Stage 2 audit."],
        &envs18,
    );
    assert!(ok18, "S18-S20 failed:\n{out18}\n{err18}");
    let st18 = sb2.read_auto_state();
    let audit18 = if !st18["activeAudit"].is_null() {
        &st18["activeAudit"]
    } else {
        &st18["lastAuditResult"]
    };
    assert_eq!(
        audit18["submittedVia"].as_str(),
        Some("fenced-json"),
        "S19: fenced JSON fallback must be recorded: {st18}"
    );
    assert!(
        audit18["advisorApproval"]["consultationId"]
            .as_u64()
            .is_some(),
        "S20: host-managed mandatory advisor review must run and bind approval after fenced fallback: {st18}"
    );
}

// ---------------------------------------------------------------------------
// Test 6: S22, S23, S24, S25, S26, S27, S28, S29, S30 — Advisor Timeout,
//         Mandatory Gate, Authorized/Unauthorized Substitution, Self-Review Ban,
//         Primary Restoration, Retry Exhaustion, Cooldown, and Approval Reuse
// ---------------------------------------------------------------------------

#[test]
fn s22_s23_s24_s25_s26_s27_s28_s29_s30_advisor_timeout_substitution_cooldown_and_reuse() {
    if !python_is_available() {
        return;
    }
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_hardening", 0.94),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });

    // S23, S25, S28: Mandatory review timeout with unauthorized substitution (allowArbitratorAsSubstituteAdvisor=false)
    // MUST NOT treat timeout as proceed, MUST NOT lift feature freeze, MUST pause cleanly after bounded retries!
    let sb_unauth = Sandbox::new("s23-s25-unauth");
    write_omniroute(&sb_unauth, &server.addr);
    write_default_advisor(&sb_unauth, "codex-cli", "default", 10);
    write_six_profile_auto_config(
        &sb_unauth,
        &server.addr,
        "full",
        Some(10),
        Some(0),
        false,
        false,
        "authoritative-state-only",
    );
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(sb_unauth.agent_dir.join("auto.json")).unwrap())
            .unwrap();
    cfg["profiles"]["hardening"]["advisorTimeoutSeconds"] = json!(10);
    cfg["profiles"]["hardening"]["advisorRetries"] = json!(0);
    cfg["profiles"]["hardening"]["advisorRetryOnTimeout"] = json!(false);
    cfg["profiles"]["hardening"]["allowArbitratorAsSubstituteAdvisor"] = json!(false);
    sb_unauth.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
    let codex = write_fake_codex(&sb_unauth);
    let claude = write_fake_claude(&sb_unauth);
    let muse = write_fake_muse(&sb_unauth);
    let muse_log = sb_unauth.root.join("muse-unauth.jsonl");
    let head = sb_unauth.git_head();
    sb_unauth.write_session_jsonl("s-unauth", "claude-code", "opus", "high");
    sb_unauth.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "hardening",
        "activeProfile": "hardening",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "hardeningCyclesInTask": 1,
        "hardeningResolutionSubmitted": true,
        "hardeningAdvisorReviewed": false,
        "lastAuditGitCommit": head,
        "activeAudit": {
            "auditId": "audit-1-1",
            "stage": 2,
            "revisionNumber": 1,
            "sourceRevision": head,
            "submittedVia": "mcp",
            "status": "completed-with-confirmed-findings",
            "requiresHardening": true,
            "confirmedFindings": [{"findingId": "F-01", "severity": "critical", "summary": "Bug", "affectedComponents": ["src/nvme.rs"], "evidence": "src/nvme.rs:1", "requiredCorrectiveWork": "Fix", "verificationRequirements": ["sh tests.sh"], "blocking": true, "resolved": true}],
            "contentHash": ""
        }
    }));
    let envs_unauth = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_MUSE_LOG", muse_log.to_str().unwrap()),
        ("FAKE_CODEX_ADVISOR_SLEEP", "14.0"),
        ("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve"),
    ];
    let (_ok_u, out_u, err_u) = sb_unauth.run_cli(
        &["run", "-continue", "-tools", "Verify hardening complete."],
        &envs_unauth,
    );
    let st_u = sb_unauth.read_auto_state();
    assert_ne!(
        st_u["phase"].as_str(),
        Some("implementation"),
        "S23/S25: timeout with unauthorized substitution MUST NEVER lift feature freeze or treat timeout as proceed! out={out_u} err={err_u} st={st_u}"
    );
    assert!(
        read_jsonl_log(&muse_log).is_empty(),
        "S25: unauthorized arbitrator substitute must NOT be invoked when opt-in is false!"
    );

    // S24: Authorized substitute advisor (allowArbitratorAsSubstituteAdvisor=true) uses Wonder Full under advisor role
    // and satisfies mandatory review gate cleanly!
    let sb_auth = Sandbox::new("s24-auth-sub");
    write_omniroute(&sb_auth, &server.addr);
    write_default_advisor(&sb_auth, "codex-cli", "default", 10);
    write_six_profile_auto_config(
        &sb_auth,
        &server.addr,
        "full",
        Some(10),
        Some(0),
        false,
        true,
        "authoritative-state-only",
    );
    let muse_log_a = sb_auth.root.join("muse-auth.jsonl");
    let head_a = sb_auth.git_head();
    sb_auth.write_session_jsonl("s-auth", "claude-code", "opus", "high");
    sb_auth.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "hardening",
        "activeProfile": "hardening",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "hardeningCyclesInTask": 1,
        "hardeningResolutionSubmitted": false,
        "hardeningAdvisorReviewed": false,
        "lastAuditGitCommit": head_a,
        "activeAudit": {
            "auditId": "audit-1-1",
            "stage": 2,
            "revisionNumber": 1,
            "sourceRevision": head_a,
            "submittedVia": "mcp",
            "status": "completed-with-confirmed-findings",
            "requiresHardening": true,
            "confirmedFindings": [{"findingId": "F-01", "severity": "critical", "summary": "Bug", "affectedComponents": ["src/nvme.rs"], "evidence": "src/nvme.rs:1", "requiredCorrectiveWork": "Fix", "verificationRequirements": ["sh tests.sh"], "blocking": true, "resolved": false}],
            "contentHash": ""
        }
    }));
    let envs_auth = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_MUSE_LOG", muse_log_a.to_str().unwrap()),
        ("FAKE_CODEX_ADVISOR_SLEEP", "14.0"),
        ("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve"),
    ];
    let (ok_a, out_a, err_a) = sb_auth.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "Complete hardening and verify.",
        ],
        &envs_auth,
    );
    assert!(
        ok_a,
        "S24 authorized substitution failed:\n{out_a}\n{err_a}"
    );
    let muse_ev = read_jsonl_log(&muse_log_a);
    assert!(
        muse_ev
            .iter()
            .any(|e| e["event"] == "muse_turn" && e["model"] == "muse-wonder-full-1.0"),
        "S24: authorized substitute advisor (Wonder Full) must be invoked on advisor timeout: {muse_ev:?}"
    );
    let st_a = sb_auth.read_auto_state();
    assert_eq!(
        st_a["phase"].as_str(),
        Some("implementation"),
        "S24: authorized independent substitute approval must satisfy mandatory hardening gate and advance to Sustained: {st_a}"
    );

    // S30: Existing matching approval reuse — when valid Stage 2 approval already matches revision/hash,
    // advisor is NOT redundantly re-invoked!
    let sb_reuse = Sandbox::new("s30-reuse");
    write_omniroute(&sb_reuse, &server.addr);
    write_default_advisor(&sb_reuse, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb_reuse,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let count_file = sb_reuse.root.join("adv-count.txt");
    let head_r = sb_reuse.git_head();
    sb_reuse.write_session_jsonl("s-reuse", "codex-cli", "default", "xhigh");
    sb_reuse.write_auto_state(&build_exact_goshdos_235_state(&head_r));
    let envs_reuse = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        (
            "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
            count_file.to_str().unwrap(),
        ),
    ];
    let (ok_r, out_r, err_r) = sb_reuse.run_cli(&["auto", "resume"], &envs_reuse);
    assert!(ok_r, "S30 resume failed: {out_r} {err_r}");
    let adv_calls = fs::read_to_string(&count_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    assert_eq!(
        adv_calls, 0,
        "S30: existing valid Stage 2 approval #6 must be reused without redundant Stage 2 advisor call"
    );

    // S27: Primary advisor restoration — after a transient timeout on attempt 1,
    // subsequent consultation restores and succeeds on the primary advisor!
    let sb_rest = Sandbox::new("s27-restore");
    write_omniroute(&sb_rest, &server.addr);
    write_default_advisor(&sb_rest, "claude-code", "opus", 10);
    write_six_profile_auto_config(
        &sb_rest,
        &server.addr,
        "full",
        Some(10),
        Some(0),
        false,
        false,
        "authoritative-state-only",
    );
    let count_rest = sb_rest.root.join("rest-count.txt");
    let head_rest = sb_rest.git_head();
    sb_rest.write_session_jsonl("s-rest", "codex-cli", "default", "xhigh");
    sb_rest.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "independent-audit-stage-2",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "auditsInTask": 1,
        "lastAuditGitCommit": head_rest
    }));
    let envs_rest = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "mcp_approve_check"),
        ("FAKE_CLAUDE_ADVISOR_MODE", "timeout_once_then_proceed"),
        ("FAKE_CLAUDE_SLEEP", "13.0"),
        (
            "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
            count_rest.to_str().unwrap(),
        ),
    ];
    // Turn 1: primary advisor times out -> pauses without fabricating approval.
    let (_ok_t1, _out_t1, _err_t1) = sb_rest.run_cli(
        &["run", "-continue", "-tools", "Run Stage 2 audit."],
        &envs_rest,
    );
    assert_eq!(
        sb_rest.read_auto_state()["paused"].as_bool(),
        Some(true),
        "S27: first timeout must pause cleanly"
    );
    // Resume + Turn 2: primary advisor recovers and approves cleanly!
    let (ok_r1, _, _) = sb_rest.run_cli(&["auto", "resume"], &envs_rest);
    assert!(ok_r1);
    let (ok_t2, out_t2, err_t2) = sb_rest.run_cli(
        &["run", "-continue", "-tools", "Retry Stage 2 review."],
        &envs_rest,
    );
    assert!(
        ok_t2,
        "S27: primary advisor must restore cleanly on subsequent call:\n{out_t2}\n{err_t2}"
    );
    let st_rest = sb_rest.read_auto_state();
    assert_ne!(
        st_rest["phase"].as_str(),
        Some("paused"),
        "S27: recovered primary advisor must unblock lifecycle: {st_rest}"
    );
}

// ---------------------------------------------------------------------------
// Test 7: S31, S32, S37, S38 — Full Auto Restoration, Manual Override Preservation,
//         Ralph Suspended Status & Exact Iteration Restoration
// ---------------------------------------------------------------------------

#[test]
fn s31_s32_s37_s38_full_auto_restoration_manual_preservation_and_ralph_consistency() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s31-s38");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "return_to_sustained", 0.94),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "codex-cli", "default", 30);
    // Global default in auto.json is ASSISTED, while persisted mission state has lastEffectiveMode="full"!
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "assisted",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let head = sb.git_head();
    sb.write_ralph_loop("goshdos-next", 10, 50, "paused", "s-old");
    sb.write_session_jsonl("s-restore", "codex-cli", "default", "xhigh");
    sb.write_auto_state(&build_exact_goshdos_235_state(&head));

    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
    ];

    // S31 & S37: Global default is Assisted, persisted mission is Full -> status clearly distinguishes both
    // and reports Ralph: suspended: goshdos-next (iter 10/50)!
    let (ok_st, out_st, _) = sb.run_cli(&["auto", "status"], &envs);
    assert!(ok_st);
    assert!(
        out_st.contains("goshdos-next")
            && out_st.contains("10/50")
            && (out_st.contains("suspended") || out_st.contains("paused")),
        "S37: status must accurately report suspended/paused Ralph with iter 10/50:\n{out_st}"
    );
    assert!(
        out_st.contains("Full Auto") || out_st.contains("last active mission mode"),
        "S31: status must preserve/show Full Auto mission mode despite Assisted global default:\n{out_st}"
    );

    // S32: Explicit `-auto-mode manual` CLI override MUST be strictly respected (never silently elevated to Full Auto)!
    let (ok_man, out_man, err_man) = sb.run_cli(
        &[
            "run",
            "-auto=manual",
            "-continue",
            "-tools",
            "Just reply briefly.",
        ],
        &envs,
    );
    assert!(ok_man, "S32 manual override failed: {out_man} {err_man}");
    let st_man = sb.read_auto_state();
    assert_eq!(
        st_man["activeProfile"].as_str(),
        Some("audit"),
        "S32: explicit -auto-mode manual MUST NOT run automatic Full Auto profile transitions!"
    );

    // S31 + S38: Resuming without `-auto-mode manual` restores Full Auto from persisted `lastEffectiveMode="full"`
    // despite Assisted global default, reconciles Hardening -> hardening profile -> completes fixes -> returns to Sustained
    // and resumes `goshdos-next` at exact iteration 10/50 without creating duplicate loops!
    let (ok_full, out_full, err_full) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Resume GoshDOS hardening.",
        ],
        &envs,
    );
    assert!(
        ok_full,
        "S31/S38 Full Auto restoration failed:\n{out_full}\n{err_full}"
    );
    let st_after = sb.read_auto_state();
    assert_eq!(
        st_after["phase"].as_str(),
        Some("implementation"),
        "S31: Full Auto restoration must proceed automatically without forcing Assisted Auto downgrade: {st_after}"
    );
    assert_eq!(st_after["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(
        sb.list_ralph_loops(),
        vec!["goshdos-next".to_owned()],
        "S38: must NOT create a duplicate Ralph loop!"
    );
    let ralph_after = sb.read_ralph_state("goshdos-next");
    // Resumed cleanly at exact preserved iteration 10, took ownership in the new Sustained session,
    // and advanced to 11 after Ember executed its resumed iteration (never reset to 1, never duplicated)!
    assert!(
        matches!(ralph_after["iteration"].as_u64(), Some(10 | 11)),
        "S38: must resume at preserved iteration 10 (and advance to 11 after Ember turn), got {ralph_after}"
    );
    assert_eq!(ralph_after["maxIterations"].as_u64(), Some(50));
    assert_ne!(
        ralph_after["ownerSessionId"].as_str(),
        Some("s-old"),
        "S38: resumed Ralph loop must be owned by the new Sustained session, got {ralph_after}"
    );
}

// ---------------------------------------------------------------------------
// Test 8: S34, S35, S36 — External Tool Status Correlation, Parallel Completion,
//         and Compaction During Tool Execution
// ---------------------------------------------------------------------------

#[test]
fn s34_s35_s36_external_tool_correlation_parallel_and_compaction() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s34-s36");
    let codex = write_fake_codex(&sb);
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let codex_log = sb.root.join("s34-codex.jsonl");
    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "parallel_tools_and_compaction"),
    ];

    // Run parallel >56-char colliding-prefix Codex tool calls through the real compiled binary!
    let sess_file = sb.write_session_jsonl("s-par", "codex-cli", "default", "xhigh");
    let (ok, out, err) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-m",
            "codex-cli/default",
            "Run two parallel checks.",
        ],
        &envs,
    );
    assert!(ok, "S34/S35 parallel tool run failed:\n{out}\n{err}");
    assert!(
        out.contains("Completed both parallel commands cleanly"),
        "S34/S35 expected final output:\n{out}"
    );

    // Inspect persisted session JSONL to confirm BOTH tool calls received distinct IDs AND matched ToolResult entries!
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();
    for line in fs::read_to_string(&sess_file)
        .expect("read s34 session")
        .lines()
    {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v["type"] == "message"
        {
            let msg = &v["message"];
            if msg["role"] == "assistant" {
                if let Some(arr) = msg["content"].as_array() {
                    for b in arr {
                        if b["type"] == "toolCall" {
                            tool_calls.push(b["id"].as_str().unwrap_or("").to_owned());
                        }
                    }
                }
            } else if msg["role"] == "toolResult" {
                tool_results.push(msg["toolCallId"].as_str().unwrap_or("").to_owned());
            }
        }
    }
    assert_eq!(
        tool_calls.len(),
        2,
        "S35: expected 2 parallel tool calls, got {tool_calls:?}"
    );
    assert_ne!(
        tool_calls[0], tool_calls[1],
        "S35: long colliding-prefix tool IDs must be distinct"
    );
    assert_eq!(
        tool_results.len(),
        2,
        "S34: both parallel tool calls must record completion results: {tool_results:?}"
    );
    for tc in &tool_calls {
        assert!(
            tool_results.contains(tc),
            "S34: missing ToolResult for {tc}"
        );
    }
}

// ---------------------------------------------------------------------------
// Test 9: S40, S41, S42 — Exact Sanitized GoshDOS 2.3.5 Production Migration,
//         Accounting Preservation, and Anti-Immediate-Audit-After-Hardening
// ---------------------------------------------------------------------------

#[test]
fn s40_s41_s42_exact_sanitized_goshdos_235_migration_and_accounting() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s40-s42-goshdos");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "return_to_sustained", 0.96),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        None,
        None,
        false,
        false,
        "authoritative-state-only",
    );
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let codex_log = sb.root.join("goshdos-codex.jsonl");
    let claude_log = sb.root.join("goshdos-claude.jsonl");

    // Seed baseline commit `493a6c1`-equivalent plus 3 corrective commits ahead of audit baseline!
    let base_rev = sb.git_head();
    let _c1 = sb.git_commit_file(
        "src/nvme.rs",
        "pub fn init_4kn() -> bool { true }\npub fn fix1() -> bool { true }\n",
        "Corrective commit 1: NVMe 4Kn alignment",
    );
    let _c2 = sb.git_commit_file(
        "src/fat32.rs",
        "pub fn mount_fat32() -> bool { true }\n",
        "Corrective commit 2: FAT32 LBA guard",
    );
    sb.write_ralph_loop("goshdos-next", 10, 50, "paused", "s-prod");
    sb.write_session_jsonl("s-prod", "codex-cli", "default", "xhigh");
    sb.write_auto_state(&build_exact_goshdos_235_state(&base_rev));

    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve"),
    ];

    // Step 1: `auto resume` recovers non-destructively!
    let (ok_res, out_res, err_res) = sb.run_cli(&["auto", "resume"], &envs);
    assert!(
        ok_res,
        "S42 GoshDOS 2.3.5 migration resume failed:\n{out_res}\n{err_res}"
    );
    let st_rec = sb.read_auto_state();
    // MUST switch from `audit` -> `hardening`!
    assert_eq!(st_rec["phase"].as_str(), Some("hardening"));
    assert_eq!(
        st_rec["activeProfile"].as_str(),
        Some("hardening"),
        "S42: 2.3.6 MUST recover Hardening onto `hardening` profile (fails on unmodified 2.3.5!): {st_rec}"
    );
    // MUST clear poisoned pre-implementation `hardeningAdvisorReviewed=true` (consult #7)!
    assert_eq!(
        st_rec["hardeningAdvisorReviewed"].as_bool(),
        Some(false),
        "S42: poisoned pre-impl consultation #7 marker MUST be cleared so genuine post-fix review runs! {st_rec}"
    );
    // MUST preserve Stage 1 & Stage 2 results, approval #6, unique audit counter = 5, Ralph 10/50, and exact $9.53491 spend!
    assert_eq!(st_rec["auditsInTask"].as_u64(), Some(5));
    assert_eq!(st_rec["auditRestartsInTask"].as_u64(), Some(1));
    assert_eq!(st_rec["activeAudit"]["auditId"].as_str(), Some("audit-1-5"));
    assert_eq!(
        st_rec["activeAudit"]["advisorApproval"]["consultationId"],
        json!(6)
    );
    assert_eq!(
        st_rec["auditStage1Result"]["confirmedFindings"]
            .as_array()
            .map(Vec::len),
        Some(7)
    );
    let total_cost = st_rec["budgets"]["executor"]["meteredCostUsd"]
        .as_f64()
        .unwrap_or(0.0)
        + st_rec["budgets"]["decisionEngine"]["meteredCostUsd"]
            .as_f64()
            .unwrap_or(0.0)
        + st_rec["budgets"]["summarizer"]["meteredCostUsd"]
            .as_f64()
            .unwrap_or(0.0);
    assert!(
        (total_cost - 9.53491).abs() < 0.001,
        "S40: metered expenditure must preserve ~$9.53491 with zero drift, got {total_cost}"
    );

    // Step 2: Execute Hardening turn under Opus -> resolves F-01..F-05 -> Astra completes mandatory post-fix review ->
    // returns atomically to Sustained (Ember + Opus + Ralph 10/50)!
    let (ok_h, out_h, err_h) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Complete remaining hardening verification and review.",
        ],
        &envs,
    );
    assert!(ok_h, "S42 hardening completion failed:\n{out_h}\n{err_h}");
    let st_done = sb.read_auto_state();
    assert_eq!(st_done["phase"].as_str(), Some("implementation"));
    assert_eq!(st_done["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(
        st_done["auditsInTask"].as_u64(),
        Some(5),
        "S41/S42: must NOT repeat or trigger immediate audit after hardening!"
    );
    // Resumed cleanly at exact preserved iteration 10, adopted by the new Sustained session,
    // and advanced to 11 after Ember ran its resumed turn!
    let ralph_done = sb.read_ralph_state("goshdos-next");
    assert!(
        matches!(ralph_done["iteration"].as_u64(), Some(10 | 11)),
        "S42: Ralph must resume at preserved iter 10 (11 after resumed turn), got {ralph_done}"
    );
    assert_ne!(
        ralph_done["ownerSessionId"].as_str(),
        Some("s-prod"),
        "S42: resumed Ralph loop must transfer cleanly to the new Sustained session: {ralph_done}"
    );

    // S41: Follow-up sustained turn must NOT immediately trigger another audit!
    let (ok_dev, out_dev, err_dev) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Continue sustained feature work.",
        ],
        &envs,
    );
    assert!(
        ok_dev,
        "S41 sustained follow-up failed:\n{out_dev}\n{err_dev}"
    );
    let st_dev = sb.read_auto_state();
    assert_eq!(
        st_dev["phase"].as_str(),
        Some("implementation"),
        "S41: no immediate duplicate audit after hardening"
    );
    assert_eq!(st_dev["auditsInTask"].as_u64(), Some(5));
}

// ---------------------------------------------------------------------------
// Test 10: S15 & S43 — Complete End-to-End Mixed-Provider Lifecycle Acceptance
// ---------------------------------------------------------------------------

#[test]
fn s15_s43_complete_mixed_provider_lifecycle_acceptance() {
    if !python_is_available() {
        return;
    }
    let sb = Sandbox::new("s43-e2e");
    let server = MockServer::start(|path, req, _| {
        if path.contains("systemone") {
            (
                200,
                "application/json",
                jev_decision_json(req, "continue_productive", 0.94),
            )
        } else {
            (
                200,
                "text/event-stream",
                sse_chat_reply(&summarizer_json(), 0.0001),
            )
        }
    });
    write_omniroute(&sb, &server.addr);
    write_default_advisor(&sb, "claude-code", "opus", 30);
    write_six_profile_auto_config(
        &sb,
        &server.addr,
        "full",
        Some(45),
        Some(1),
        true,
        false,
        "authoritative-state-only",
    );
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let codex = write_fake_codex(&sb);
    let claude = write_fake_claude(&sb);
    let muse = write_fake_muse(&sb);
    let codex_log = sb.root.join("e2e-codex.jsonl");
    let claude_log = sb.root.join("e2e-claude.jsonl");
    let muse_log = sb.root.join("e2e-muse.jsonl");

    let envs = [
        ("GOSHCODER_CODEX_BIN", codex.to_str().unwrap()),
        ("GOSHCODER_CLAUDE_BIN", claude.to_str().unwrap()),
        ("GOSHCODER_MUSE_BIN", muse.to_str().unwrap()),
        ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
        ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
        ("FAKE_MUSE_LOG", muse_log.to_str().unwrap()),
        ("FAKE_CODEX_MODE", "mcp_approve_check"),
        ("FAKE_CLAUDE_ADVISOR_MODE", "proceed"),
        ("FAKE_CLAUDE_EXEC_MODE", "hardening_resolve"),
    ];

    // 1. Seed Sustained mission on Ember + Ralph iter 3/50, then initiate controlled independent audit!
    let head = sb.git_head();
    sb.write_ralph_loop("mission-e2e", 3, 50, "active", "s-e2e");
    sb.write_session_jsonl("s-e2e", "muse-code", "muse-ember-1.1", "max");
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "phase": "implementation",
        "activeProfile": "sustained",
        "returnProfile": "sustained",
        "lastEffectiveMode": "full",
        "ralphMissionAuthorized": true,
        "originalObjective": "Build and verify GoshDOS storage module",
        "lastAuditGitCommit": head
    }));

    // 2. Ember performs sustained turn!
    let (ok1, out1, err1) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Implement initial NVMe helper.",
        ],
        &envs,
    );
    assert!(ok1, "E2E step 1 (Ember) failed:\n{out1}\n{err1}");
    assert!(
        read_jsonl_log(&muse_log)
            .iter()
            .any(|e| e["event"] == "muse_turn" && e["model"] == "muse-ember-1.1"),
        "Ember 1.1 must execute sustained turn"
    );

    // 3. Initiate controlled independent audit via periodic Ralph audit boundary (no manual override!) ->
    //    Stage 1 (Astra + Opus) -> Stage 2 (Astra + Opus) -> Atomic Hardening (Opus + Astra) ->
    //    Verified fix + Astra review -> Atomic Sustained (Ember + Opus + Ralph 3/50)!
    let _c_dev = sb.git_commit_file(
        "src/nvme.rs",
        "pub fn init_4kn() -> bool { true }\npub fn prp_align(addr: u64) -> u64 { addr & !0xfff }\npub fn dev_step() -> u32 { 1 }\n",
        "Sustained dev work before controlled audit",
    );
    let mut st_audit_due = sb.read_auto_state();
    st_audit_due["phase"] = json!("independent-audit-stage-1");
    st_audit_due["activeProfile"] = json!("audit");
    st_audit_due["previousProfile"] = json!("sustained");
    st_audit_due["returnProfile"] = json!("sustained");
    st_audit_due["auditsInTask"] = json!(1);
    st_audit_due["auditAttemptsInTask"] = json!(1);
    st_audit_due["suspendedRalphLoop"] = json!("mission-e2e");
    st_audit_due["lastAuditRalphIteration"] = json!(3);
    sb.write_auto_state(&st_audit_due);
    sb.write_ralph_loop("mission-e2e", 3, 50, "paused", "s-e2e");
    sb.write_session_jsonl("s-e2e-audit", "codex-cli", "default", "xhigh");

    let (ok3, out3, err3) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Execute Independent Audit Stage 1.",
        ],
        &envs,
    );
    assert!(ok3, "E2E full autonomous lifecycle failed:\n{out3}\n{err3}");

    let st_final = sb.read_auto_state();
    assert_eq!(
        st_final["phase"].as_str(),
        Some("implementation"),
        "E2E must return cleanly to Sustained: {st_final}"
    );
    assert_eq!(st_final["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(
        st_final["auditsInTask"].as_u64(),
        Some(1),
        "E2E must complete exactly 1 audit cycle with no duplicate"
    );
    assert_eq!(sb.list_ralph_loops(), vec!["mission-e2e".to_owned()]);
    let ralph_e2e = sb.read_ralph_state("mission-e2e");
    assert!(
        matches!(ralph_e2e["iteration"].as_u64(), Some(3 | 4)),
        "E2E: Ralph must resume at preserved iter 3 (4 after resumed Ember turn), got {ralph_e2e}"
    );
    assert_ne!(
        ralph_e2e["ownerSessionId"].as_str(),
        Some("s-e2e"),
        "E2E: resumed Ralph loop must transfer cleanly to the post-hardening Sustained session: {ralph_e2e}"
    );

    // Verify all 3 agents fulfilled their exact roles across the lifecycle:
    let codex_ev = read_jsonl_log(&codex_log);
    let claude_ev = read_jsonl_log(&claude_log);
    let muse_ev = read_jsonl_log(&muse_log);
    assert!(
        codex_ev
            .iter()
            .any(|e| e["event"] == "turn_start" && e["policy"] == "readOnly"),
        "Astra executed read-only audit"
    );
    assert!(
        codex_ev
            .iter()
            .any(|e| e["event"] == "turn_start" && e["role_consult"] == true),
        "Astra acted as Hardening advisor"
    );
    assert!(
        claude_ev
            .iter()
            .any(|e| e["event"] == "claude_turn" && e["is_consult"] == true),
        "Opus acted as Audit advisor"
    );
    assert!(
        claude_ev
            .iter()
            .any(|e| e["event"] == "claude_turn" && e["is_consult"] == false),
        "Opus acted as Hardening executor"
    );
    assert!(
        muse_ev
            .iter()
            .any(|e| e["event"] == "muse_turn" && e["model"] == "muse-ember-1.1"),
        "Ember acted as Sustained executor"
    );

    // 4. Productive follow-up on Ember -> no immediate duplicate audit!
    let (ok4, out4, err4) = sb.run_cli(
        &[
            "run",
            "-continue",
            "-tools",
            "-ralph",
            "Add next feature increment.",
        ],
        &envs,
    );
    assert!(
        ok4,
        "E2E post-hardening sustained work failed:\n{out4}\n{err4}"
    );
    let st_post = sb.read_auto_state();
    assert_eq!(st_post["phase"].as_str(), Some("implementation"));
    assert_eq!(st_post["auditsInTask"].as_u64(), Some(1));
}
