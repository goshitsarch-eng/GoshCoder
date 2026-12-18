//! Compiled-binary production-path regression and acceptance tests for
//! GoshCoder 2.3.5 — Deterministic Lifecycle Reliability & Production Continuation.
//!
//! Exercises the ACTUAL compiled `goshcoder` executable (or `GOSHCODER_TEST_BIN`
//! when proving pre-fix failures against the 2.3.4 baseline binary) through
//! realistic external coding-agent protocol fixtures (Codex CLI `app-server` +
//! real `goshcoder agent-relay` MCP helper, Claude Code `stream-json` + MCP
//! relay, Muse Code `muse serve` + MCP relay), native executors, and loopback
//! OpenRouter/OmniRoute HTTP servers.
//!
//! Strictly hermetic: isolated `HOME`, `CODEX_HOME`, `GOSHCODER_AGENT_DIR`,
//! loopback sockets, and local git repositories. Simulated protocol fixtures do
//! NOT claim live third-party provider verification.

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
// Isolated workspace + agent_dir sandbox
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
            "goshcoder-v235-{label}-{}-{seq}",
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
            "[package]\nname = \"goshdos-sim\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            workspace.join("src/nvme.rs"),
            "pub fn init_4kn() -> bool { true }\n",
        )
        .expect("write nvme.rs");
        fs::write(workspace.join("README.md"), "# GoshDOS\n").expect("write README");
        fs::write(
            workspace.join("tests.sh"),
            "#!/bin/sh\necho 'all 12 kernel tests passed'\nexit 0\n",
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
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        self.agent_dir
            .join("auto")
            .join(format!("state-{hex}.json"))
    }

    fn write_auto_state(&self, val: &Value) {
        let p = self.auto_state_path();
        fs::create_dir_all(p.parent().unwrap()).expect("mkdir auto state dir");
        fs::write(&p, serde_json::to_string_pretty(val).unwrap()).expect("write auto state");
    }

    fn read_auto_state(&self) -> Value {
        let text = fs::read_to_string(self.auto_state_path()).expect("read auto state");
        serde_json::from_str(&text).expect("parse auto state")
    }

    fn write_ralph_loop(&self, name: &str, iteration: u64, status: &str, owner: &str) {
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
            "maxIterations": 100,
            "itemsPerIteration": 1,
            "reflectEvery": 5,
            "reflectInstructions": "",
            "active": status == "active",
            "status": status,
            "startedAt": "2026-12-13T00:00:00Z",
            "lastReflectionAt": 5,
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
        extra_entries: &[Value],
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
        let path = dir.join(format!("2026-12-13T10-00-00-000Z_{id}.jsonl"));
        let mut entries = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": id,
                "timestamp": "2026-12-13T10:00:00.000Z",
                "cwd": canonical.to_string_lossy(),
                "name": format!("GoshDOS ({id})")
            }),
            json!({
                "type": "model_change",
                "id": "e1",
                "parentId": null,
                "timestamp": "2026-12-13T10:00:01.000Z",
                "provider": provider,
                "modelId": model_id
            }),
            json!({
                "type": "thinking_level_change",
                "id": "e2",
                "parentId": "e1",
                "timestamp": "2026-12-13T10:00:02.000Z",
                "thinkingLevel": thinking
            }),
            json!({
                "type": "message",
                "id": "e3",
                "parentId": "e2",
                "timestamp": "2026-12-13T10:00:03.000Z",
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": "Conduct Independent Audit Stage 1 on GoshDOS."}],
                    "timestamp": 1797156003000i64
                }
            }),
            json!({
                "type": "message",
                "id": "e4",
                "parentId": "e3",
                "timestamp": "2026-12-13T10:00:20.000Z",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "GoshCoder recorded the authoritative result under audit-1-5, Stage 1, with requiresHardening=true. Stage 1 is complete. Stage 2 reconciliation and independent verification of corrective work remain outstanding."}],
                    "provider": provider,
                    "model": model_id,
                    "api": "openai-completions",
                    "stopReason": "stop",
                    "timestamp": 1797156020000i64,
                    "usage": {"input": 65000, "output": 5505, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 70505, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}}
                }
            }),
        ];
        entries.extend(extra_entries.iter().cloned());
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
        cmd.env("TYPESAFE_API_KEY", "test-jev-key");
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
// Loopback HTTP server for OpenRouter/OmniRoute/Jev/Summarizer/Native models
// ---------------------------------------------------------------------------

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

type Handler =
    Arc<dyn Fn(&str, &str, &Value) -> (u16, String, Vec<(String, String)>, String) + Send + Sync>;

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &Value) -> (u16, String, Vec<(String, String)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let handler: Handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                return;
                            }
                            let parts: Vec<&str> = req_line.split_whitespace().collect();
                            if parts.len() < 2 {
                                return;
                            }
                            let method = parts[0].to_owned();
                            let path = parts[1].to_owned();
                            let mut content_len = 0usize;
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).unwrap_or(0) == 0
                                    || hdr == "\r\n"
                                    || hdr == "\n"
                                {
                                    break;
                                }
                                if let Some((k, v)) = hdr.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut buf = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut buf);
                            }
                            let body_json: Value =
                                serde_json::from_slice(&buf).unwrap_or_else(|_| json!({}));
                            let (status, ct, extra_hdrs, resp_body) = h(&method, &path, &body_json);
                            let reason = match status {
                                200 => "OK",
                                429 => "Too Many Requests",
                                503 => "Service Unavailable",
                                _ => "Error",
                            };
                            let mut resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                resp_body.len()
                            );
                            for (k, v) in extra_hdrs {
                                resp.push_str(&format!("{k}: {v}\r\n"));
                            }
                            resp.push_str("\r\n");
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.write_all(resp_body.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn sse_text_with_usage(model: &str, text: &str, cost_usd: f64) -> String {
    let c1 = json!({
        "id": "chatcmpl-v235",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let c2 = json!({
        "id": "chatcmpl-v235",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 500,
            "completion_tokens": 100,
            "total_tokens": 600,
            "cost": cost_usd
        }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn sse_tool_calls_with_usage(model: &str, calls: &[(&str, &str, Value)], cost_usd: f64) -> String {
    let tc: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (id, name, args))| {
            json!({
                "index": i,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": serde_json::to_string(args).unwrap()}
            })
        })
        .collect();
    let c1 = json!({
        "id": "chatcmpl-tc-v235",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": tc}, "finish_reason": null}]
    });
    let c2 = json!({
        "id": "chatcmpl-tc-v235",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {
            "prompt_tokens": 500,
            "completion_tokens": 120,
            "total_tokens": 620,
            "cost": cost_usd
        }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn jev_decision_json(
    req: &Value,
    preferred_choice: &str,
    confidence: f64,
    cost_usd: f64,
) -> String {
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
                            [
                                "continue_audit",
                                "continue_hardening",
                                "continue_productive",
                                "productive_progress",
                                "hardening_verified",
                                "return_to_sustained",
                                "sustained",
                                "continue",
                            ]
                            .into_iter()
                            .find(|k| c.contains_key(*k))
                            .map(str::to_owned)
                            .or_else(|| c.keys().next().cloned())
                        }
                    })
                    .unwrap_or_else(|| preferred_choice.to_owned());
                answers.insert(
                    qid.clone(),
                    json!({
                        "type": "choice",
                        "choice": pick,
                        "probabilities": { pick.clone(): confidence },
                        "confidence": confidence
                    }),
                );
            } else {
                answers.insert(
                    qid.clone(),
                    json!({"type": "noul", "noul": 0.10, "confidence": confidence}),
                );
            }
        }
    }
    json!({
        "model": "jev-1.14-20261014",
        "answers": answers,
        "usage": {"input_tokens": 200, "output_tokens": 0, "cost": cost_usd}
    })
    .to_string()
}

fn summarizer_json() -> String {
    json!({
        "projectRequirements": ["Build and harden GoshDOS x86_64 kernel and NVMe 4Kn storage stack"],
        "architecturalDecisions": ["Preserve two-stage independent audit separation and sustained Ralph continuity"],
        "implementationCompleted": ["GoshDOS audit and hardening work progressed deterministically"],
        "filesAndComponents": ["src/nvme.rs", "Cargo.toml"],
        "confirmedDefects": [],
        "pendingWork": ["Proceed deterministically with next lifecycle stage"],
        "failedApproaches": [],
        "testResults": ["sh tests.sh passed"],
        "verificationLimitations": ["Loopback test fixture"],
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
            {"id": "google/gemini-neon", "name": "Gemini Neon", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "toolCalling": true, "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.0}},
            {"id": "opus-advisor", "name": "Opus 5.5", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}},
            {"id": "haiku-55", "name": "Claude Haiku 5.5", "contextWindow": 200000, "maxTokens": 8192, "reasoning": false, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}},
            {"id": "hardening-exec", "name": "Hardening Exec", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}},
            {"id": "sustained-exec", "name": "Sustained Exec", "contextWindow": 200000, "maxTokens": 16384, "reasoning": true, "toolCalling": true, "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}}
        ]
    });
    sb.write_agent_file(
        "omniroute.json",
        &serde_json::to_string_pretty(&omni).unwrap(),
    );
}

fn split_role_target(spec: &str, thinking: &str) -> Value {
    let (provider, model) = spec.split_once('/').unwrap_or(("omni", spec));
    let eff_thinking = if provider == "omni" && thinking == "xhigh" {
        "high"
    } else {
        thinking
    };
    let mut obj = json!({
        "provider": provider,
        "model": model,
        "thinking": eff_thinking
    });
    if matches!(provider, "codex-cli" | "claude-code" | "muse-code") {
        obj["auth"] = json!("agent-login");
    }
    obj
}

fn write_advisor_settings(sb: &Sandbox, model: &str, policy: &str) {
    let (provider, model_id) = model.split_once('/').unwrap_or(("omni", model));
    sb.write_agent_file(
        "advisor.json",
        &serde_json::to_string_pretty(&json!({
            "enabled": true,
            "provider": provider,
            "model": model_id,
            "thinking": if provider == "omni" { "high" } else { "xhigh" },
            "policy": policy,
            "auth": if matches!(provider, "claude-code" | "codex-cli" | "muse-code") {
                "agent-login"
            } else {
                "api-key"
            },
            "maxPerTask": 30,
            "maxPerSession": 60,
            "maxRevisionRounds": 3,
            "independence": "significant",
            "timeoutSeconds": 30,
            "retries": 0
        }))
        .unwrap(),
    );
}

fn goshdos_7_confirmed_findings_json() -> Vec<Value> {
    (1..=7)
        .map(|i| {
            json!({
                "findingId": format!("F-0{i}"),
                "severity": if i <= 4 { "critical" } else { "medium" },
                "summary": format!("GoshDOS NVMe/FAT32 defect #{i} in src/nvme.rs:{i}0"),
                "affectedComponents": ["src/nvme.rs"],
                "evidence": format!("src/nvme.rs:{i}0"),
                "requiredCorrectiveWork": format!("Fix invariant #{i} in src/nvme.rs"),
                "verificationRequirements": ["sh tests.sh"],
                "blocking": i <= 4
            })
        })
        .collect()
}

fn goshdos_1_suspected_finding_json() -> Vec<Value> {
    vec![json!({
        "findingId": "S-01",
        "severity": "low",
        "summary": "Potential timeout jitter on slow USB 4Kn bridge",
        "affectedComponents": ["src/nvme.rs"],
        "evidence": "src/nvme.rs:1",
        "requiredCorrectiveWork": "Verify USB reset delay",
        "verificationRequirements": ["sh tests.sh"],
        "blocking": false
    })]
}

/// Builds the EXACT 2.3.4 GoshDOS persisted state described in Section 3 & 11.
fn exact_goshdos_234_state(head_commit: &str) -> Value {
    let mut all_findings = Vec::new();
    // 7 confirmed from audit-1-5 (4 blocking + 3 non-blocking) + 2 pre-existing open non-blocking = 9 total open, 4 blocking.
    for i in 1..=7 {
        all_findings.push(json!({
            "findingId": format!("F-0{i}"),
            "severity": if i <= 4 { "critical" } else { "medium" },
            "summary": format!("GoshDOS NVMe/FAT32 defect #{i} in src/nvme.rs:{i}0"),
            "affectedComponents": ["src/nvme.rs"],
            "evidence": format!("src/nvme.rs:{i}0"),
            "requiredCorrectiveWork": format!("Fix invariant #{i} in src/nvme.rs"),
            "verificationRequirements": ["sh tests.sh"],
            "blocking": i <= 4,
            "resolved": false,
            "recordedAtMs": 1797156015000i64
        }));
    }
    for i in 8..=9 {
        all_findings.push(json!({
            "findingId": format!("F-0{i}"),
            "severity": "low",
            "summary": format!("Prior open follow-up finding #{i}"),
            "affectedComponents": ["src/nvme.rs"],
            "evidence": "src/nvme.rs:1",
            "requiredCorrectiveWork": "Address follow-up",
            "verificationRequirements": ["sh tests.sh"],
            "blocking": false,
            "resolved": false,
            "recordedAtMs": 1797100000000i64
        }));
    }

    json!({
        "schemaVersion": 1,
        "taskId": 1,
        "mode": "full",
        "phase": "independent-audit-stage-1",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "originalObjective": "Build and harden GoshDOS x86_64 kernel and storage stack",
        "paused": false,
        "auditsInTask": 5,
        "auditAttemptsInTask": 5,
        "auditRestartsInTask": 1,
        "archivedAuditAttempts": [{
            "auditId": "audit-1-5",
            "stage": 1,
            "archivedAtMs": 1797155000000i64,
            "previousAuditor": "openrouter/google/gemini-neon",
            "replacementAuditor": "codex-cli/default",
            "reason": "auditor reassigned via profile reapply; restarted independently",
            "previousSessionId": "goshdos-neon-prev",
            "narrativeExcerpt": "Incomplete Gemini Neon assessment prior to HTTP 429 exhaustion.",
            "confirmedFindingsCount": 0,
            "suspectedFindingsCount": 0
        }],
        "activeAudit": {
            "auditId": "audit-1-5",
            "stage": 1,
            "status": "completed-with-confirmed-findings",
            "startedAtMs": 1797155100000i64,
            "completedAtMs": 1797156015000i64,
            "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
            "confirmedFindings": goshdos_7_confirmed_findings_json(),
            "suspectedFindings": goshdos_1_suspected_finding_json(),
            "roadmapRecommendations": ["Add 4Kn boundary stress test"],
            "requiresHardening": true,
            "rawNarrativeExcerpt": "Stage 1 independent audit recorded 7 confirmed and 1 suspected finding via MCP relay.",
            "submittedVia": "mcp-relay",
            "revisionNumber": 1,
            "advisorReviewCompleted": false,
            "gitCommitAtAudit": head_commit
        },
        "auditFindings": all_findings,
        "budgets": {
            "executor": {
                "calls": 12,
                "inputTokens": 65000,
                "outputTokens": 5505,
                "meteredCostUsd": 9.53484,
                "isSubscriptionOrAgent": false
            },
            "byModel": {
                "openrouter/google/gemini-neon": {
                    "provider": "openrouter",
                    "model": "google/gemini-neon",
                    "roles": ["Executor"],
                    "calls": 12,
                    "inputTokens": 65000,
                    "outputTokens": 5505,
                    "meteredCostUsd": 9.53484,
                    "unknownCostCalls": 0
                }
            }
        },
        "history": [{
            "id": 17,
            "timestampMs": 1797156025000i64,
            "trigger": "task-continuation",
            "category": "independent_audit",
            "complexity": 4,
            "risk": "high",
            "selectedProfile": "audit",
            "confidence": 0.94,
            "jevConfidence": 0.94,
            "jevRecommendation": "independent-audit-stage-1",
            "confidenceKind": "jev-validated",
            "decisionAuthority": "jev-validated",
            "jevRecommendationStatus": "accepted",
            "policyOutcome": "accepted",
            "fromPhase": "independent-audit-stage-1",
            "toPhase": "independent-audit-stage-1",
            "fromProfile": "audit",
            "toProfile": "audit",
            "contextStrategy": "continue",
            "succeeded": true,
            "rationale": "Retain independent-audit-stage-1"
        }]
    })
}

/// Realistic Python Codex CLI `app-server` protocol fixture that speaks JSON-RPC
/// and connects to GoshCoder's REAL `goshcoder agent-relay` MCP server!
fn write_fake_codex_mcp(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time, uuid

LOG = os.environ.get("FAKE_CODEX_LOG")
MODE = os.environ.get("FAKE_CODEX_MODE", "stage1_confirmed_then_stage2_blocking")
DUP_MCP = os.environ.get("FAKE_CODEX_DUPLICATE_MCP") == "1"
UNRELATED_ADV = os.environ.get("FAKE_CODEX_UNRELATED_ADVISOR") == "1"
ADV_BEFORE_END = os.environ.get("FAKE_CODEX_ADVISOR_BEFORE_END") == "1"
ACCOUNT = os.environ.get("FAKE_CODEX_ACCOUNT", "chatgpt")
out_lock = threading.Lock()
threads = {}

def log(entry):
    if LOG:
        with open(LOG, "a") as h:
            h.write(json.dumps(entry) + "\n")

def send(msg):
    with out_lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()

def notify(thread, turn, method, **params):
    send({"method": method, "params": {"threadId": thread, "turnId": turn, **params}})

def call_mcp(servers, tool_name, arguments):
    srv = (servers or {}).get("goshcoder")
    if not srv:
        return {"error": "no goshcoder mcp server configured"}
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
        rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-codex", "version": "1"}})
        listed = rpc(2, "tools/list", {}).get("result", {}).get("tools", [])
        tool_names = [t["name"] for t in listed]
        res = rpc(3, "tools/call", {"name": tool_name, "arguments": arguments})
        return {"tools": tool_names, "response": res}
    finally:
        try:
            proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()

def confirmed_7():
    return [
        {
            "findingId": f"F-0{i}",
            "severity": "critical" if i <= 4 else "medium",
            "summary": f"GoshDOS NVMe defect #{i} in src/nvme.rs:{i}0",
            "affectedComponents": ["src/nvme.rs"],
            "evidence": f"src/nvme.rs:{i}0",
            "requiredCorrectiveWork": f"Fix invariant #{i} in src/nvme.rs",
            "verificationRequirements": ["sh tests.sh"],
            "blocking": i <= 4
        }
        for i in range(1, 8)
    ]

def suspected_1():
    return [{
        "findingId": "S-01",
        "severity": "low",
        "summary": "Potential USB 4Kn timing jitter",
        "affectedComponents": ["src/nvme.rs"],
        "evidence": "src/nvme.rs:1",
        "requiredCorrectiveWork": "Verify reset delay",
        "verificationRequirements": ["sh tests.sh"],
        "blocking": False
    }]

def say(thread, turn, text):
    item = "msg_" + uuid.uuid4().hex[:8]
    notify(thread, turn, "item/started", item={"type": "agentMessage", "id": item, "text": ""})
    notify(thread, turn, "item/agentMessage/delta", itemId=item, delta=text)
    notify(thread, turn, "item/completed", item={"type": "agentMessage", "id": item, "text": text})

def finish(thread, turn, status="completed", error=None):
    last = {"inputTokens": 2400, "cachedInputTokens": 1200, "outputTokens": 180, "reasoningOutputTokens": 40, "totalTokens": 2580}
    notify(thread, turn, "thread/tokenUsage/updated", tokenUsage={"last": last, "total": last, "modelContextWindow": 272000})
    send({"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": turn, "status": status, "items": [], "error": error}}})

def run_turn(thread, turn, text):
    info = threads[thread]
    info["turns"] += 1
    lower = text.lower()
    is_audit_clarify = ("structured audit result required" in lower) or ("submit_audit_result" in lower)
    is_stage2 = ("stage 2" in lower) or ("reconciliation" in lower and "stage 1" in lower)
    is_revision = ("advisor" in lower and "revise" in lower) or ("cite_nvme_prp2_line_214" in lower) or ("address" in lower and "objection" in lower)
    is_hardening = (not is_stage2) and (not is_audit_clarify) and (("resolve_audit_findings" in lower) or ("feature-freeze" in lower) or ("hardening phase" in lower))

    log({
        "event": "turn",
        "turn_idx": info["turns"],
        "sandbox": info.get("sandbox"),
        "policy": info.get("policy"),
        "has_goshcoder_mcp": "goshcoder" in (info.get("mcp") or {}),
        "is_stage2": is_stage2,
        "is_revision": is_revision,
        "is_hardening": is_hardening,
        "prompt_head": text[:2000]
    })

    if UNRELATED_ADV and not is_stage2 and info["turns"] == 1:
        adv_res = call_mcp(info.get("mcp"), "consult_advisor", {
            "category": "planning",
            "reason": "General engineering sanity check before writing report.",
            "objective": "Sanity check layout of GoshDOS NVMe code.",
            "proposed_approach": "Inspect src/nvme.rs and check 4Kn handling.",
            "questions": ["Does the inspection scope look reasonable?"]
        })
        log({"event": "mcp_unrelated_advisor", "result": adv_res})

    if is_hardening:
        res = call_mcp(info.get("mcp"), "resolve_audit_findings", {
            "resolvedFindingIds": ["F-01", "F-02", "F-03", "F-04"],
            "verificationSummary": "Ran sh tests.sh; all 12 kernel tests passed.",
            "resolutionEvidence": "Resolved all blocking NVMe defects cleanly and verified with sh tests.sh."
        })
        log({"event": "mcp_resolve_hardening", "result": res})
        say(thread, turn, "Resolved all blocking findings F-01..F-04 and verified with sh tests.sh.")
        return finish(thread, turn)

    if MODE == "stage1_clean_then_stage2_clean":
        payload = {
            "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
            "completionStatus": "completed-clean",
            "requiresHardening": False,
            "confirmedFindings": [],
            "suspectedFindings": [],
            "roadmapRecommendations": []
        }
    elif is_revision:
        f = confirmed_7()
        f[0]["evidence"] = "src/nvme.rs:214 (CITE_NVME_PRP2_LINE_214)"
        payload = {
            "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
            "completionStatus": "completed-with-confirmed-findings",
            "requiresHardening": True,
            "confirmedFindings": f,
            "suspectedFindings": suspected_1(),
            "roadmapRecommendations": ["Add 4Kn boundary test"]
        }
    else:
        payload = {
            "scopeReviewed": ["src/nvme.rs", "Cargo.toml"],
            "completionStatus": "completed-with-confirmed-findings",
            "requiresHardening": True,
            "confirmedFindings": confirmed_7(),
            "suspectedFindings": suspected_1(),
            "roadmapRecommendations": ["Add 4Kn boundary test"]
        }

    r1 = call_mcp(info.get("mcp"), "submit_audit_result", payload)
    log({"event": "mcp_submit_audit", "stage2": is_stage2, "revision": is_revision, "result": r1})
    if DUP_MCP:
        r2 = call_mcp(info.get("mcp"), "submit_audit_result", payload)
        log({"event": "mcp_submit_audit_duplicate", "result": r2})
    if ADV_BEFORE_END:
        adv_r = call_mcp(info.get("mcp"), "consult_advisor", {
            "category": "final_review",
            "reason": "Review Stage 1 audit findings before ending turn.",
            "objective": "Independent Audit Stage 1 review",
            "proposed_approach": "Advance to Stage 2 reconciliation with 7 confirmed and 1 suspected findings.",
            "questions": ["Are the Stage 1 findings ready to advance to Stage 2?"]
        })
        log({"event": "mcp_advisor_before_end", "result": adv_r})

    say(thread, turn, f"Submitted structured {'Stage 2' if is_stage2 else 'Stage 1'} audit result via MCP relay.")
    finish(thread, turn)

def handle(msg):
    method = msg.get("method")
    params = msg.get("params") or {}
    ident = msg.get("id")
    if method == "initialize":
        send({"id": ident, "result": {"userAgent": "fake-codex-v235/0", "platformFamily": "unix", "platformOs": "linux"}})
    elif method == "initialized":
        pass
    elif method == "account/read":
        acc = {"chatgpt": {"type": "chatgpt", "email": None, "planType": "pro"}, "apikey": {"type": "apiKey"}}.get(ACCOUNT)
        send({"id": ident, "result": {"account": acc, "requiresOpenaiAuth": True}})
    elif method == "account/rateLimits/read":
        now_s = int(time.time())
        send({"id": ident, "result": {"rateLimits": {
            "planType": "pro",
            "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": now_s + 10800},
            "secondary": {"usedPercent": 6, "windowDurationMins": 10080, "resetsAt": now_s + 400000}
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
        threads[tid] = {
            "cwd": params.get("cwd") or os.getcwd(),
            "sandbox": params.get("sandbox"),
            "policy": None,
            "turns": 0,
            "mcp": (params.get("config") or {}).get("mcp_servers") or {}
        }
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
        threading.Thread(target=run_turn, args=(tid, turn, text), daemon=True).start()
    elif method in ("turn/interrupt", "thread/unsubscribe", "thread/compact/start"):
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

/// Realistic Python Claude Code `stream-json` stand-in supporting BOTH:
/// - Advisor reviews (Step 1 + Step 2, `proceed` or `revise_once_then_proceed`)
/// - Executor Independent Audit turns with `--tools Read,Glob,Grep` + `--mcp-config` relay!
fn write_fake_claude_mcp(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, uuid

LOG = os.environ.get("FAKE_CLAUDE_LOG")
ADV_MODE = os.environ.get("FAKE_CLAUDE_ADVISOR_MODE", "proceed")
ADV_COUNT_FILE = os.environ.get("FAKE_CLAUDE_ADVISOR_COUNT_FILE")

def log(entry):
    if LOG:
        with open(LOG, "a") as h:
            h.write(json.dumps(entry) + "\n")

def option(name, default=None):
    args = sys.argv[1:]
    return args[args.index(name) + 1] if name in args and args.index(name) + 1 < len(args) else default

def bump_adv_count():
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
        rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-claude", "version": "1"}})
        listed = rpc(2, "tools/list", {}).get("result", {}).get("tools", [])
        res = rpc(3, "tools/call", {"name": tool_name, "arguments": arguments})
        return {"tools": [t["name"] for t in listed], "response": res}
    finally:
        try:
            proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()

def say(line):
    sys.stdout.write(json.dumps(line) + "\n")
    sys.stdout.flush()

def main():
    args = sys.argv[1:]
    mcp_servers = {}
    if option("--mcp-config"):
        try:
            mcp_servers = json.load(open(option("--mcp-config"))).get("mcpServers") or {}
        except Exception:
            mcp_servers = {}
    log({"event": "start", "args": args, "mcp_names": sorted(mcp_servers.keys())})
    session = option("--resume") or option("--session-id") or str(uuid.uuid4())
    turns = 0

    def emit_reply(text):
        ident = "msg_" + uuid.uuid4().hex[:8]
        usage = {"input_tokens": 400, "output_tokens": 90, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
        say({"type": "assistant", "session_id": session, "parent_tool_use_id": None,
             "message": {"id": ident, "role": "assistant", "model": option("--model", "claude-opus-5-5"),
                         "content": [{"type": "text", "text": text}], "usage": usage}})
        say({"type": "result", "subtype": "success", "is_error": False, "result": text, "session_id": session,
             "num_turns": turns, "total_cost_usd": 0.0, "stop_reason": "end_turn",
             "usage": {"input_tokens": 400, "output_tokens": 90}, "permission_denials": [],
             "modelUsage": {option("--model", "claude-opus-5-5"): {"inputTokens": 400, "outputTokens": 90, "contextWindow": 1000000}}})

    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        frame = json.loads(raw)
        if frame.get("type") != "user":
            continue
        turns += 1
        content = frame.get("message", {}).get("content", "")
        if isinstance(content, list):
            text = "\n".join(p.get("text", "") for p in content if isinstance(p, dict))
        else:
            text = str(content)
        lower = text.lower()
        is_advisor_prompt = ("deliberately not been shown" in lower) or ("step 2 of 2" in lower) or ("recommendation status" in lower) or ("advisor" in lower and "goshcoder" in lower and "submit_audit_result" not in lower and "goshcoder" not in mcp_servers)

        if is_advisor_prompt or not mcp_servers:
            if "deliberately not been shown" in lower and "step 2 of 2" not in lower:
                emit_reply("Step 1 independent view: evidence supports validating findings carefully before advancing.")
                continue
            cnum = bump_adv_count()
            log({"event": "advisor_consultation", "count": cnum, "prompt_head": text[:240]})
            if ADV_MODE == "revise_once_then_proceed" and cnum == 1:
                emit_reply(
                    "1. Assessment\nInitial Stage 1 submission needs exact line citation.\n\n"
                    "2. Risks and blind spots\n- Missing exact line citation CITE_NVME_PRP2_LINE_214.\n\n"
                    "3. Concrete recommendations\n- Cite CITE_NVME_PRP2_LINE_214 in finding F-01.\n\n"
                    "4. Verification\n- Run sh tests.sh.\n\n"
                    "5. Confidence\nhigh\n\n"
                    "6. Recommendation status\nrevise\n"
                )
            else:
                emit_reply(
                    "1. Assessment\nVerified structured audit evidence and findings.\n\n"
                    "2. Risks and blind spots\nNone blocking stage progression.\n\n"
                    "3. Concrete recommendations\nProceed to the next deterministic lifecycle stage.\n\n"
                    "4. Verification\nEnsure sh tests.sh runs during hardening.\n\n"
                    "5. Confidence\nhigh\n\n"
                    "6. Recommendation status\nproceed\n"
                )
            continue

        # Executor mode with MCP relay!
        is_stage2 = ("stage 2" in lower) or ("reconciliation" in lower and "stage 1" in lower)
        payload = {
            "scopeReviewed": ["src/nvme.rs"],
            "completionStatus": "completed-with-confirmed-findings",
            "requiresHardening": True,
            "confirmedFindings": [{
                "findingId": "F-01",
                "severity": "critical",
                "summary": "Claude Code audit finding in src/nvme.rs:10",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:10",
                "requiredCorrectiveWork": "Fix src/nvme.rs:10",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": True
            }],
            "suspectedFindings": [],
            "roadmapRecommendations": []
        }
        res = call_mcp(mcp_servers, "submit_audit_result", payload)
        log({"event": "claude_executor_mcp_submit", "stage2": is_stage2, "result": res})
        emit_reply(f"Claude Code submitted {'Stage 2' if is_stage2 else 'Stage 1'} structured result via MCP relay.")
    return 0

if __name__ == "__main__":
    sys.exit(main())
"#;
    sb.write_exec_script("fake-claude", script)
}

/// Realistic Python Muse Code `muse serve` stand-in supporting read-only audit
/// + MCP relay `submit_audit_result`!
fn write_fake_muse_mcp(sb: &Sandbox) -> PathBuf {
    let script = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time, uuid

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

def call_mcp(mcp_servers, tool_name, arguments):
    srv = None
    if isinstance(mcp_servers, dict):
        srv = mcp_servers.get("goshcoder")
    elif isinstance(mcp_servers, list):
        for s in mcp_servers:
            if s.get("name") == "goshcoder":
                srv = s
                break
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
        rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake-muse", "version": "1"}})
        listed = rpc(2, "tools/list", {}).get("result", {}).get("tools", [])
        res = rpc(3, "tools/call", {"name": tool_name, "arguments": arguments})
        return {"tools": [t["name"] for t in listed], "response": res}
    finally:
        try:
            proc.stdin.close()
            proc.wait(timeout=10)
        except Exception:
            proc.kill()

def run_turn(sid, tid, text):
    info = sessions[sid]
    notify("turn/started", {"sessionId": sid, "turnId": tid, "commandId": tid, "sourceRange": {}, "viewCursor": "s"})
    lower = text.lower()
    is_stage2 = ("stage 2" in lower) or ("reconciliation" in lower and "stage 1" in lower)
    res = call_mcp(info.get("mcp"), "submit_audit_result", {
        "scopeReviewed": ["src/nvme.rs"],
        "completionStatus": "completed-with-confirmed-findings",
        "requiresHardening": True,
        "confirmedFindings": [{
            "findingId": "F-01",
            "severity": "critical",
            "summary": "Muse Code audit finding in src/nvme.rs:10",
            "affectedComponents": ["src/nvme.rs"],
            "evidence": "src/nvme.rs:10",
            "requiredCorrectiveWork": "Fix src/nvme.rs:10",
            "verificationRequirements": ["sh tests.sh"],
            "blocking": True
        }],
        "suspectedFindings": [],
        "roadmapRecommendations": []
    })
    log({"event": "muse_executor_mcp_submit", "stage2": is_stage2, "permissionProfile": info.get("permissionProfile"), "approvalMode": info.get("approvalMode"), "result": res})
    iid = str(uuid.uuid4())
    reply = f"Muse Code submitted {'Stage 2' if is_stage2 else 'Stage 1'} structured result via MCP relay."
    notify("item/started", {"sessionId": sid, "viewCursor": "1", "sourceRange": {}, "item": {"itemId": iid, "kind": "agentMessage", "status": "inProgress", "revision": 1, "turnId": tid, "text": ""}})
    notify("item/delta", {"sessionId": sid, "itemId": iid, "delta": reply, "viewCursor": "2"})
    notify("item/completed", {"sessionId": sid, "viewCursor": "3", "sourceRange": {}, "item": {"itemId": iid, "kind": "agentMessage", "status": "completed", "revision": 1, "turnId": tid, "text": reply, "messagePhase": "finalAnswer"}})
    usage = {"inputTokens": 900, "outputTokens": 110, "cachedTokens": 0, "reasoningTokens": 10}
    notify("session/tokenUsage", {"sessionId": sid, "turnId": tid, "modelId": "muse-wonder-full-1.0", "promptTokens": 900, "totalTokens": 1010, "usage": usage, "cumulative": {"promptTokens": 900, "outputTokens": 110, "totalTokens": 1010, "cachedTokens": 0, "reasoningTokens": 10, "completions": 1}, "sourceRange": {}, "viewCursor": "tu"})
    notify("turn/completed", {"sessionId": sid, "turnId": tid, "terminal": "completed", "sourceRange": {}, "viewCursor": "4", "usage": usage})

def handle(msg):
    method = msg.get("method")
    params = msg.get("params") or {}
    ident = msg.get("id")
    if method == "initialize":
        send({"id": ident, "result": {
            "experimentalApi": False,
            "grantedCapabilities": ["sessionMcp"],
            "museHome": "/tmp/fake-muse",
            "platformFamily": "unix",
            "platformOs": "linux",
            "sandboxAvailability": "available",
            "schema": {"version": 1, "fingerprint": "sha256:" + "0" * 64},
            "serverInfo": {"name": "fake-muse", "version": "1.4.28"},
            "sessionDurability": "durable",
            "userAgent": "fake-muse/1.4.28"
        }})
    elif method == "initialized":
        pass
    elif method == "model/list":
        send({"id": ident, "result": {
            "providerId": "meta", "profileId": None, "source": "fakeCatalog",
            "models": [{
                "modelId": "muse-wonder-full-1.0", "displayLabel": "Wonder Full 1.0",
                "isActive": False, "isDefault": True, "providerId": "meta",
                "contextLimit": 1048576, "outputLimit": 131072,
                "cost": None, "description": None, "profileId": None, "releaseDate": None
            }]
        }})
    elif method in ("session/start", "session/resume"):
        sid = params.get("sessionId") or ("muse_" + uuid.uuid4().hex[:8])
        sessions[sid] = {
            "mcp": (params.get("config") or {}).get("mcpServers"),
            "permissionProfile": params.get("permissionProfile"),
            "approvalMode": params.get("approvalMode")
        }
        log({"event": "session_start", "permissionProfile": params.get("permissionProfile"), "approvalMode": params.get("approvalMode"), "has_mcp": bool(sessions[sid]["mcp"])})
        send({"id": ident, "result": {
            "session": {"sessionId": sid, "status": "idle", "modelId": params.get("modelId") or "muse-wonder-full-1.0"},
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

fn auto_config_json(
    addr: &str,
    mode: &str,
    audit_executor: &str,
    advisor_model: &str,
    sustained_ralph: bool,
) -> Value {
    let adv_target = split_role_target(advisor_model, "xhigh");
    let arb_target = split_role_target("omni/opus-advisor", "high");
    json!({
        "version": 1,
        "mode": mode,
        "nonInteractive": true,
        "defaultProfile": "sustained",
        "maxHardeningContinuationTurns": 6,
        "decision": {
            "provider": "typesafe",
            "model": "jev-1.14-20261014",
            "endpoint": addr,
            "timeoutSeconds": 4,
            "maxRetries": 0,
            "confidenceThreshold": 0.70,
            "highImpactConfidenceThreshold": 0.85,
            "minIntervalSeconds": 0,
            "maxDecisionsPerTask": 50,
            "maxDecisionsPerSession": 120,
            "cacheEnabled": false,
            "onFailure": "pause"
        },
        "summarizer": {
            "enabled": true,
            "provider": "omni",
            "model": "haiku-55",
            "thinking": "off"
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
        "rateLimitRecovery": {
            "enabled": true,
            "maxRetries": 1,
            "initialBackoffSeconds": 1,
            "maxBackoffSeconds": 1,
            "respectRetryAfter": true,
            "maxTotalWaitSeconds": 2,
            "autoContinueAfterWait": true,
            "neverFallbackToMetered": true
        },
        "budgets": {
            "maxTaskCostUsd": 100.0,
            "maxSessionCostUsd": 50.0
        },
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": split_role_target("omni/sustained-exec", "high"),
                "advisorEnabled": true,
                "advisor": adv_target.clone(),
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 30,
                "arbitratorEnabled": true,
                "arbitrator": arb_target.clone(),
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": sustained_ralph,
                "ralphMaxIterations": 100,
                "verificationRequired": true
            },
            "audit": {
                "name": "audit",
                "role": "audit",
                "executor": split_role_target(audit_executor, "xhigh"),
                "advisorEnabled": true,
                "advisor": adv_target.clone(),
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 30,
                "arbitratorEnabled": true,
                "arbitrator": arb_target.clone(),
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": false,
                "verificationRequired": false
            },
            "hardening": {
                "name": "hardening",
                "role": "hardening",
                "executor": split_role_target("omni/hardening-exec", "xhigh"),
                "advisorEnabled": true,
                "advisor": adv_target,
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 30,
                "arbitratorEnabled": true,
                "arbitrator": arb_target,
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": false,
                "verificationRequired": true
            }
        }
    })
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

// ===========================================================================
// Scenarios #1, #2, #6, #7, #16, #37, #38:
// Codex MCP relay Stage 1 (confirmed + clean), advisor before/after completion,
// Jev retains Stage 1 at 94% overridden deterministically, no idle deadlock,
// no redispatch of completed Stage 1, read-only sandbox + MCP relay verified.
// ===========================================================================
#[test]
fn s01_s02_s06_s07_s16_codex_mcp_stage1_confirmed_and_clean_with_jev_94_override() {
    if !python_is_available() {
        return;
    }

    // --- Case A: #1, #6, #16, #37, #38 (confirmed findings + Jev retains Stage 1 at 94%) ---
    {
        let sb = Sandbox::new("s01-codex-mcp-confirmed");
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        let claude_log = sb.root.join("claude.jsonl");
        let adv_count = sb.root.join("adv-count.txt");

        let jev_calls = Arc::new(AtomicUsize::new(0));
        let jev_calls_s = Arc::clone(&jev_calls);
        let hardening_turns = Arc::new(AtomicUsize::new(0));
        let hardening_turns_s = Arc::clone(&hardening_turns);

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    jev_calls_s.fetch_add(1, Ordering::SeqCst);
                    // Simulate exact production Jev retention of Stage 1 at 94%!
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.001),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0005),
                    );
                }
                if model == "hardening-exec" {
                    let ht = hardening_turns_s.fetch_add(1, Ordering::SeqCst);
                    // Stop cleanly in hardening so we can inspect Stage 1 -> Stage 2 -> Hardening transition!
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            &format!("Hardening turn #{ht}: noted 4 blocking findings."),
                            0.0,
                        ),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("fallback", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit GoshDOS NVMe 4Kn driver",
            "auditsInTask": 1,
            "auditAttemptsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "codex-cli/default",
                "Perform Independent Audit Stage 1 on GoshDOS.",
            ],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
                ("FAKE_CODEX_MODE", "stage1_confirmed_then_stage2_blocking"),
            ],
        );

        let st = sb.read_auto_state();
        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        let s1_turns = turns
            .iter()
            .filter(|t| !t["is_stage2"].as_bool().unwrap_or(false))
            .count();
        let s2_turns = turns
            .iter()
            .filter(|t| t["is_stage2"].as_bool().unwrap_or(false))
            .count();

        assert_eq!(
            s1_turns, 1,
            "Stage 1 MUST run exactly once and never redispatch!\nturns={turns:#?}\nstderr:\n{err}"
        );
        assert_eq!(
            s2_turns, 1,
            "Stage 1 completion MUST automatically advance to Stage 2 exactly once!\nturns={turns:#?}\nstderr:\n{err}"
        );
        // Verify official Codex read-only sandbox + goshcoder MCP relay were both active during audit!
        assert!(
            turns[0]["has_goshcoder_mcp"].as_bool().unwrap_or(false),
            "Codex audit turn must receive goshcoder MCP relay"
        );
        assert!(
            turns[0]["sandbox"] == "read-only" || turns[0]["policy"] == "readOnly",
            "Codex audit turn must use official read-only sandbox: {:?}",
            turns[0]
        );
        // Verify deterministic progression reached Hardening despite Jev 94% Stage-1 retention!
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "Must deterministically advance Stage 1 -> Stage 2 -> Hardening even when Jev returns 94% Stage 1 retention!\nstate={st:#?}\nstderr:\n{err}"
        );
        assert_eq!(
            st["auditsInTask"], 1,
            "Stage 2 must NOT increment unique audit cycles"
        );
        assert!(
            st["auditStage1Result"].is_object(),
            "Stage 1 structured evidence and approval must be preserved in auditStage1Result"
        );
        assert!(
            st["auditStage1Result"]["advisorApproval"].is_object(),
            "Stage 1 advisor approval binding must be persisted"
        );
        assert_eq!(
            st["auditStage1Result"]["confirmedFindings"]
                .as_array()
                .map(|a| a.len()),
            Some(7),
            "All 7 confirmed Stage 1 findings must be preserved"
        );
        assert!(
            hardening_turns.load(Ordering::SeqCst) >= 1,
            "Hardening executor must have been dispatched automatically"
        );
    }

    // --- Case B: #2 & #7 (clean Stage 1 + advisor consultation arrives before turn completion) ---
    {
        let sb = Sandbox::new("s02-codex-mcp-clean");
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "return_to_sustained", 0.95, 0.001),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0005),
                    );
                }
                if model == "sustained-exec" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Continuing sustained GoshDOS development.",
                            0.0,
                        ),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Verify clean GoshDOS storage module",
            "auditsInTask": 1,
            "auditAttemptsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "codex-cli/default",
                "Audit clean GoshDOS storage module.",
            ],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                ("FAKE_CODEX_MODE", "stage1_clean_then_stage2_clean"),
                ("FAKE_CODEX_ADVISOR_BEFORE_END", "1"),
            ],
        );

        let st = sb.read_auto_state();
        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        assert_eq!(
            turns.len(),
            2,
            "Clean Stage 1 must advance to Stage 2 exactly once (total 2 audit turns)\nturns={turns:#?}\nstderr:\n{err}"
        );
        assert_eq!(
            st["phase"], "implementation",
            "Clean two-stage audit must return to implementation/sustained!\nstate={st:#?}\nstderr:\n{err}"
        );
        assert_eq!(st["auditsInTask"], 1);
    }
}

// ===========================================================================
// Scenarios #3, #4, #5:
// Native executor, Claude Code bridge (read-only + relay-only MCP),
// and Muse Code bridge (permissionProfile :read-only + denyUnmatched + MCP)
// all follow the exact unified authoritative lifecycle completion path!
// ===========================================================================
#[test]
fn s03_s04_s05_native_claude_and_muse_bridge_stage1_progression() {
    if !python_is_available() {
        return;
    }

    // --- #3: Native executor submits Stage 1 via native `submit_audit_result` ---
    {
        let sb = Sandbox::new("s03-native-stage1");
        let native_turns = Arc::new(AtomicUsize::new(0));
        let native_turns_s = Arc::clone(&native_turns);
        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                let msgs = req["messages"].to_string();
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.001),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "opus-advisor" {
                    if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2")
                    {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(
                                model,
                                "Step 1 independent view: findings warrant hardening.",
                                0.0,
                            ),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nVerified.\n\n2. Risks\nNone.\n\n3. Recommendations\nProceed.\n\n4. Verification\nsh tests.sh\n\n5. Confidence\nhigh\n\n6. Recommendation status\nproceed\n",
                            0.0,
                        ),
                    );
                }
                if model == "google/gemini-neon" {
                    let n = native_turns_s.fetch_add(1, Ordering::SeqCst);
                    if n == 0 || n == 2 {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_tool_calls_with_usage(
                                model,
                                &[(
                                    if n == 0 { "tc-s1" } else { "tc-s2" },
                                    "submit_audit_result",
                                    json!({
                                        "scopeReviewed": ["src/nvme.rs"],
                                        "completionStatus": "completed-with-confirmed-findings",
                                        "requiresHardening": true,
                                        "confirmedFindings": [{
                                            "findingId": "F-01",
                                            "severity": "critical",
                                            "summary": "Native audit defect in src/nvme.rs:10",
                                            "affectedComponents": ["src/nvme.rs"],
                                            "evidence": "src/nvme.rs:10",
                                            "requiredCorrectiveWork": "Fix src/nvme.rs:10",
                                            "verificationRequirements": ["sh tests.sh"],
                                            "blocking": true
                                        }],
                                        "suspectedFindings": [],
                                        "roadmapRecommendations": []
                                    }),
                                )],
                                0.01,
                            ),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Native structured audit result registered.",
                            0.01,
                        ),
                    );
                }
                if model == "hardening-exec" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Entered hardening from native audit.", 0.0),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit native GoshDOS",
            "auditsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "omni/google/gemini-neon",
                "Run Stage 1 native audit.",
            ],
            &[],
        );
        let st = sb.read_auto_state();
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "Native Stage 1 -> Stage 2 -> Hardening must work deterministically!\nstate={st:#?}\nstderr:\n{err}"
        );
        assert_eq!(st["auditsInTask"], 1);
    }

    // --- #4: Claude Code bridge submits Stage 1 via MCP relay under ReadOnly ---
    {
        let sb = Sandbox::new("s04-claude-bridge");
        let fake_claude = write_fake_claude_mcp(&sb);
        let claude_log = sb.root.join("claude.jsonl");
        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                let msgs = req["messages"].to_string();
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "opus-advisor" {
                    if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2")
                    {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(model, "Step 1 independent view.", 0.0),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nOK\n\n6. Recommendation status\nproceed\n",
                            0.0,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening ready.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "claude-code/opus",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Claude Code bridge independent audit",
            "auditsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "claude-code/opus",
                "Audit GoshDOS via Claude Code.",
            ],
            &[
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CLAUDE_LOG", claude_log.to_str().unwrap()),
            ],
        );
        let st = sb.read_auto_state();
        let logs = read_jsonl_log(&claude_log);
        let start_ev = logs
            .iter()
            .find(|e| e["event"] == "start")
            .expect("claude start log");
        let args_str = start_ev["args"].to_string();
        assert!(
            args_str.contains("Read,Glob,Grep"),
            "Claude Code audit must enforce official read-only --tools Read,Glob,Grep: {args_str}"
        );
        assert!(
            args_str.contains("mcp__goshcoder__submit_audit_result")
                && args_str.contains("mcp__goshcoder__consult_advisor"),
            "Claude Code read-only audit must allowlist relay-only mcp__goshcoder__* tools: {args_str}"
        );
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "Claude Code MCP relay Stage 1 -> Stage 2 -> Hardening must advance deterministically!\nstate={st:#?}\nstderr:\n{err}"
        );
    }

    // --- #5: Muse Code bridge submits Stage 1 via MCP relay under :read-only + denyUnmatched ---
    {
        let sb = Sandbox::new("s05-muse-bridge");
        let fake_muse = write_fake_muse_mcp(&sb);
        let muse_log = sb.root.join("muse.jsonl");
        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                let msgs = req["messages"].to_string();
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "opus-advisor" {
                    if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2")
                    {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(model, "Step 1 independent view.", 0.0),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nOK\n\n6. Recommendation status\nproceed\n",
                            0.0,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening ready.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "muse-code/muse-wonder-full-1.0",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Muse Code bridge independent audit",
            "auditsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "muse-code/muse-wonder-full-1.0",
                "Audit GoshDOS via Muse Code.",
            ],
            &[
                ("GOSHCODER_MUSE_BIN", fake_muse.to_str().unwrap()),
                ("FAKE_MUSE_LOG", muse_log.to_str().unwrap()),
            ],
        );
        let st = sb.read_auto_state();
        let logs = read_jsonl_log(&muse_log);
        let start_ev = logs
            .iter()
            .find(|e| e["event"] == "session_start")
            .expect("muse start log");
        assert_eq!(start_ev["permissionProfile"], ":read-only");
        assert_eq!(start_ev["approvalMode"], "denyUnmatched");
        assert_eq!(start_ev["has_mcp"], true);
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "Muse Code MCP relay Stage 1 -> Stage 2 -> Hardening must advance deterministically!\nstate={st:#?}\nstderr:\n{err}"
        );
    }
}

// ===========================================================================
// Scenarios #8, #9, #10, #11, #12:
// Advisor association: genuinely missing -> initiated; unrelated general
// `proceed` verdict -> rejected & audit-specific review initiated; matching
// audit-specific approval -> reused with 0 redundant consultations; advisor
// `revise` -> feedback reaches executor & re-reviewed; revised submission
// invalidates prior approval (negative control).
// ===========================================================================
#[test]
fn s08_s09_s10_s11_s12_advisor_association_missing_unrelated_matching_revise_and_invalidation() {
    if !python_is_available() {
        return;
    }

    // --- #8 & #9: Unrelated general `proceed` verdict exists; `advisor_reviewed=false` ---
    // Verify general `proceed` NEVER satisfies mandatory audit review, AND Full Auto
    // automatically initiates the audit-specific Opus review and advances to Stage 2!
    {
        let sb = Sandbox::new("s08-s09-unrelated-proceed");
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        let adv_count = sb.root.join("adv-count.txt");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening acknowledgement.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit GoshDOS with prior unrelated advisor proceed",
            "auditsInTask": 1
        }));

        // FAKE_CODEX_UNRELATED_ADVISOR=1 makes Codex call general `planning` consult_advisor -> `proceed`
        // BEFORE submitting `submit_audit_result`!
        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "codex-cli/default",
                "Audit GoshDOS Stage 1.",
            ],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
                ("FAKE_CODEX_UNRELATED_ADVISOR", "1"),
            ],
        );

        let st = sb.read_auto_state();
        let total_adv: usize = fs::read_to_string(&adv_count)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        // 1 general planning consultation + 1 mandatory Stage 1 audit-specific review + 1 mandatory Stage 2 audit-specific review = 3!
        assert!(
            total_adv >= 3,
            "Unrelated general `proceed` MUST NOT satisfy mandatory audit review; expected >=3 consultations (1 general + Stage 1 + Stage 2), got {total_adv}\nstate={st:#?}\nstderr:\n{err}"
        );
        let s1_approval = &st["auditStage1Result"]["advisorApproval"];
        assert_eq!(s1_approval["auditId"], "audit-1-1");
        assert_eq!(s1_approval["stage"], 1);
        assert_eq!(s1_approval["reviewPurpose"], "audit-stage-1-review");
        assert_eq!(s1_approval["verdict"], "proceed");
        assert!(!s1_approval["contentHash"].as_str().unwrap_or("").is_empty());
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "s08/s09 must reach hardening after audit-specific review!\nstate={st:#?}"
        );
    }

    // --- #10: Valid audit-specific `proceed` approval ALREADY exists -> reused without redundant consultation! ---
    {
        let sb = Sandbox::new("s10-matching-approval-reused");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let adv_count = sb.root.join("adv-count.txt");
        let codex_log = sb.root.join("codex.jsonl");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening ok.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_session_jsonl("goshdos-s10", "codex-cli", "default", "xhigh", &[]);
        // Seed Stage 1 WITH matching valid `advisorApproval` bound to `audit-1-5`, stage 1, rev 1, matching hash!
        let mut s10_state = exact_goshdos_234_state(&head);
        let s10_hash = canonical_audit_content_hash(&s10_state["activeAudit"]);
        s10_state["activeAudit"]["contentHash"] = json!(s10_hash);
        s10_state["activeAudit"]["advisorReviewCompleted"] = json!(true);
        s10_state["activeAudit"]["advisorReviewConsultationId"] = json!(42);
        s10_state["activeAudit"]["advisorApproval"] = json!({
            "auditId": "audit-1-5",
            "stage": 1,
            "resultRevision": 1,
            "contentHash": s10_hash,
            "advisorIdentity": "claude-code/opus",
            "consultationId": 42,
            "reviewPurpose": "audit-stage-1-review",
            "verdict": "proceed",
            "timestampMs": 1797156020000i64,
            "outstandingObjections": []
        });
        sb.write_auto_state(&s10_state);

        // Run CLI `goshcoder auto resume` — must reuse existing Stage 1 approval with ZERO advisor calls!
        let (ok, out, err) = sb.run_cli(
            &["auto", "resume"],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
            ],
        );
        assert!(ok, "auto resume failed:\nout={out}\nerr={err}");
        let adv_calls: usize = fs::read_to_string(&adv_count)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        assert_eq!(
            adv_calls, 0,
            "Valid matching Stage 1 approval must be reused without redundant advisor consultation!\nout={out}\nerr={err}"
        );
        let st = sb.read_auto_state();
        assert_eq!(
            st["phase"], "independent-audit-stage-2",
            "Must advance immediately to Stage 2 preserving approval #42!\nstate={st:#?}"
        );
        assert_eq!(
            st["auditStage1Result"]["advisorApproval"]["consultationId"],
            42
        );
    }

    // --- #11 & #12: Advisor requests `revise` -> executor revises -> old approval invalidated! ---
    {
        let sb = Sandbox::new("s11-s12-revise-and-invalidate");
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        let adv_count = sb.root.join("adv-count.txt");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening ok.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Verify Stage 1 revise + re-review",
            "auditsInTask": 1
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "codex-cli/default",
                "Run Stage 1 audit.",
            ],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                ("FAKE_CLAUDE_ADVISOR_MODE", "revise_once_then_proceed"),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
            ],
        );
        let st = sb.read_auto_state();
        let events = read_jsonl_log(&codex_log);
        let saw_revision_turn = events
            .iter()
            .any(|e| e["event"] == "turn" && e["is_revision"] == true);
        assert!(
            saw_revision_turn,
            "Advisor `revise` objection MUST reach the executor for revision!\nevents={events:#?}\nstderr:\n{err}"
        );
        assert_eq!(
            st["auditStage1Result"]["revisionNumber"], 2,
            "Stage 1 must have recorded revision 2 after advisor `revise`!\nstate={st:#?}"
        );
        assert_eq!(
            st["auditStage1Result"]["advisorApproval"]["resultRevision"], 2,
            "Advisor approval must be bound to revision 2 (not stale revision 1)!"
        );
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "s11 must reach hardening after revision!\nstate={st:#?}"
        );

        // Negative control (#12): Manually submitting a revised Stage 1 result over an ALREADY-approved
        // Stage 1 via `/auto audit submit` MUST invalidate the earlier approval (`advisorReviewCompleted=false`,
        // `advisorApproval=null`)!
        let sb_neg = Sandbox::new("s12-revision-invalidates-approval");
        let head_neg = sb_neg.git_head();
        write_omniroute(&sb_neg, &server.addr);
        write_advisor_settings(&sb_neg, "omni/opus-advisor", "strict");
        sb_neg.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "manual",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        let mut approved_s1 = exact_goshdos_234_state(&head_neg);
        approved_s1["mode"] = json!("manual");
        let old_s1_hash = canonical_audit_content_hash(&approved_s1["activeAudit"]);
        approved_s1["activeAudit"]["contentHash"] = json!(old_s1_hash);
        approved_s1["activeAudit"]["advisorReviewCompleted"] = json!(true);
        approved_s1["activeAudit"]["advisorApproval"] = json!({
            "auditId": "audit-1-5",
            "stage": 1,
            "resultRevision": 1,
            "contentHash": old_s1_hash,
            "advisorIdentity": "claude-code/opus",
            "consultationId": 10,
            "reviewPurpose": "audit-stage-1-review",
            "verdict": "proceed",
            "timestampMs": 1797156020000i64,
            "outstandingObjections": []
        });
        sb_neg.write_auto_state(&approved_s1);

        let new_payload = serde_json::to_string(&json!({
            "scopeReviewed": ["src/nvme.rs", "src/new_changed_file.rs"],
            "completionStatus": "completed-clean",
            "requiresHardening": false,
            "confirmedFindings": [],
            "suspectedFindings": [],
            "roadmapRecommendations": []
        }))
        .unwrap();
        let (ok_sub, out_sub, err_sub) =
            sb_neg.run_cli(&["auto", "audit", "submit", &new_payload], &[]);
        assert!(
            ok_sub,
            "manual submit failed:\nout={out_sub}\nerr={err_sub}"
        );
        let st_neg = sb_neg.read_auto_state();
        assert_eq!(st_neg["activeAudit"]["revisionNumber"], 2);
        assert_eq!(
            st_neg["activeAudit"]["advisorReviewCompleted"], false,
            "NEGATIVE CONTROL #12: Revised submission MUST invalidate prior advisor approval!\nstate={st_neg:#?}"
        );
        assert!(
            st_neg["activeAudit"]["advisorApproval"].is_null(),
            "NEGATIVE CONTROL #12: Old advisorApproval binding MUST be cleared on new revision!"
        );
    }
}

// ===========================================================================
// Scenarios #13, #14, #15:
// Duplicate MCP submission, duplicate advisor completion, duplicate executor
// completion / repeated resume are strictly idempotent!
// ===========================================================================
#[test]
fn s13_s14_s15_duplicate_mcp_advisor_and_executor_events_idempotent() {
    if !python_is_available() {
        return;
    }

    let sb = Sandbox::new("s13-s14-s15-duplicates");
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let fake_codex = write_fake_codex_mcp(&sb);
    let fake_claude = write_fake_claude_mcp(&sb);
    let codex_log = sb.root.join("codex.jsonl");
    let adv_count = sb.root.join("adv-count.txt");

    let server = MockServer::start(move |_m, path, req| {
        if path.contains("/v1/systemone") || path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if path.contains("/v1/systemone") || model.contains("jev") {
                return (
                    200,
                    "application/json".to_owned(),
                    vec![],
                    jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                );
            }
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), 0.0),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Hardening acknowledgement.", 0.0),
            );
        }
        (
            200,
            "text/event-stream".to_owned(),
            vec![],
            sse_text_with_usage("m", "ok", 0.0),
        )
    });

    write_omniroute(&sb, &server.addr);
    write_advisor_settings(&sb, "claude-code/opus", "strict");
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&auto_config_json(
            &server.addr,
            "full",
            "codex-cli/default",
            "claude-code/opus",
            false,
        ))
        .unwrap(),
    );
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "mode": "full",
        "phase": "independent-audit-stage-1",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "originalObjective": "Verify idempotent duplicate MCP/advisor/executor events",
        "auditsInTask": 1
    }));

    // FAKE_CODEX_DUPLICATE_MCP=1 submits the exact same Stage 1 & Stage 2 payload TWICE in a row!
    let (_ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "codex-cli/default",
            "Audit GoshDOS with duplicate MCP.",
        ],
        &[
            ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
            ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
            ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            (
                "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                adv_count.to_str().unwrap(),
            ),
            ("FAKE_CODEX_DUPLICATE_MCP", "1"),
        ],
    );
    let st = sb.read_auto_state();
    // Duplicate MCP submission MUST NOT bump revision number, duplicate findings, or duplicate cycles!
    assert_eq!(
        st["auditStage1Result"]["revisionNumber"], 1,
        "Duplicate identical MCP submission must be idempotent (revision must stay 1)!\nstate={st:#?}\nstderr:\n{err}"
    );
    assert_eq!(
        st["auditFindings"].as_array().map(|a| a.len()),
        Some(7),
        "Duplicate MCP submission must NOT duplicate findings!"
    );
    assert_eq!(st["auditsInTask"], 1);
    assert!(
        st["activeProfile"] == "hardening"
            && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
        "s13 must reach hardening cleanly!\nstate={st:#?}"
    );
    let adv_calls: usize = fs::read_to_string(&adv_count)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    assert_eq!(
        adv_calls, 2,
        "Exactly 2 mandatory advisor consultations (1 for Stage 1, 1 for Stage 2) — zero duplicate consultations!"
    );
}

// ===========================================================================
// Scenarios #17, #18, #19, #20:
// Jev low confidence (blocking enters hardening, clean pauses negative control),
// Jev timeout, Jev malformed output, Jev HTTP 429 & HTTP 503.
// ===========================================================================
#[test]
fn s17_s18_s19_s20_jev_low_confidence_timeout_malformed_429_503() {
    for (label, jev_mode, blocking_stage2, expect_phase, expect_paused) in [
        (
            "s17-low-conf-blocking",
            "low_conf",
            true,
            "hardening",
            false,
        ),
        ("s17-low-conf-clean-neg", "low_conf", false, "paused", true),
        ("s18-timeout-blocking", "timeout", true, "hardening", false),
        (
            "s19-malformed-blocking",
            "malformed",
            true,
            "hardening",
            false,
        ),
        ("s20-http429-blocking", "http_429", true, "hardening", false),
        ("s20-http503-blocking", "http_503", true, "hardening", false),
    ] {
        let sb = Sandbox::new(label);
        let head = sb.git_head();
        let jev_mode_owned = jev_mode.to_owned();
        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                let msgs = req["messages"].to_string();
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return match jev_mode_owned.as_str() {
                        "low_conf" => (
                            200,
                            "application/json".to_owned(),
                            vec![],
                            jev_decision_json(req, "return_to_sustained", 0.31, 0.0),
                        ),
                        "timeout" => {
                            thread::sleep(Duration::from_secs(3));
                            (
                                503,
                                "application/json".to_owned(),
                                vec![],
                                "{\"error\":\"timeout\"}".to_owned(),
                            )
                        }
                        "malformed" => (
                            200,
                            "application/json".to_owned(),
                            vec![],
                            "{not valid json!!!".to_owned(),
                        ),
                        "http_429" => (
                            429,
                            "application/json".to_owned(),
                            vec![],
                            "{\"error\":\"rate_limited\"}".to_owned(),
                        ),
                        "http_503" => (
                            503,
                            "application/json".to_owned(),
                            vec![],
                            "{\"error\":\"unavailable\"}".to_owned(),
                        ),
                        _ => (
                            200,
                            "application/json".to_owned(),
                            vec![],
                            jev_decision_json(req, "enter_hardening", 0.95, 0.0),
                        ),
                    };
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "opus-advisor" {
                    if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2")
                    {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(model, "Step 1 independent view.", 0.0),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nOK\n\n6. Recommendation status\nproceed\n",
                            0.0,
                        ),
                    );
                }
                if model == "hardening-exec" || model == "sustained-exec" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Acknowledged.", 0.0),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        let mut cfg = auto_config_json(
            &server.addr,
            "full",
            "omni/google/gemini-neon",
            "omni/opus-advisor",
            false,
        );
        cfg["decision"]["timeoutSeconds"] = json!(1);
        sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
        sb.write_session_jsonl(label, "omni", "google/gemini-neon", "xhigh", &[]);

        // Seed completed Stage 2 (with matching valid advisor approval) so we directly isolate
        // Stage 2 -> Hardening / Sustained behavior under every Jev failure/confidence mode!
        let findings = if blocking_stage2 {
            json!([{
                "findingId": "F-01",
                "severity": "critical",
                "summary": "Blocking NVMe defect",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:10",
                "requiredCorrectiveWork": "Fix src/nvme.rs:10",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": true,
                "resolved": false,
                "recordedAtMs": 1797156020000i64
            }])
        } else {
            json!([])
        };
        let mut active_audit_s2 = json!({
            "auditId": "audit-1-1",
            "stage": 2,
            "status": if blocking_stage2 { "completed-with-confirmed-findings" } else { "completed-clean" },
            "startedAtMs": 1797156000000i64,
            "completedAtMs": 1797156020000i64,
            "scopeReviewed": ["src/nvme.rs"],
            "confirmedFindings": findings,
            "suspectedFindings": [],
            "roadmapRecommendations": [],
            "requiresHardening": blocking_stage2,
            "submittedVia": "mcp-relay",
            "revisionNumber": 1,
            "advisorReviewCompleted": true,
            "gitCommitAtAudit": head
        });
        let s2_hash = canonical_audit_content_hash(&active_audit_s2);
        active_audit_s2["contentHash"] = json!(s2_hash);
        active_audit_s2["advisorApproval"] = json!({
            "auditId": "audit-1-1",
            "stage": 2,
            "resultRevision": 1,
            "contentHash": s2_hash,
            "advisorIdentity": "omni/opus-advisor",
            "consultationId": 7,
            "reviewPurpose": "audit-stage-2-review",
            "verdict": "proceed",
            "timestampMs": 1797156025000i64,
            "outstandingObjections": []
        });
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-2",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": format!("Test {label}"),
            "auditsInTask": 1,
            "auditFindings": findings,
            "activeAudit": active_audit_s2
        }));

        let (_ok, _out, err) = sb.run_cli(&["auto", "resume"], &[]);
        let st = sb.read_auto_state();
        assert_eq!(
            st["phase"], expect_phase,
            "Case {label} expected phase={expect_phase}, got {}\nstate={st:#?}\nstderr:\n{err}",
            st["phase"]
        );
        assert_eq!(
            st["paused"], expect_paused,
            "Case {label} expected paused={expect_paused}\nstate={st:#?}"
        );
    }
}

// ===========================================================================
// Scenarios #21, #22, #23, #35, #40:
// EXACT 2.3.4 GoshDOS state reproduction & migration (`audit-1-5`, 7 confirmed
// + 1 suspected, 9 total open, 4 blocking, `requiresHardening=true`,
// `advisor_reviewed=false`, `$9.53484` spend, 5 unique audits, 5 attempts,
// 1 restart, 1 archived Neon attempt, Astra/Opus/Wonder + auth pins):
//   - #21: `/auto resume` in interactive line mode reconciles & advances to Stage 2
//          WITHOUT repeating Stage 1!
//   - #22: CLI `goshcoder auto resume` reconciles & advances to Stage 2!
//   - #23: Application restart (`goshcoder -continue`) reconciles automatically!
//   - #35 & #40: Preserves EVERY single field, obtains missing audit-specific Opus
//          approval without fabricating it, zero expenditure drift ($9.53484).
//
// NOTE: This test FAILS against the unmodified 2.3.4 baseline binary when run
// with `GOSHCODER_TEST_BIN=.../goshcoder-v234-baseline`!
// ===========================================================================
#[test]
fn s21_s22_s23_s35_goshdos_234_exact_migration_and_resume_paths() {
    if !python_is_available() {
        return;
    }

    // --- Subtest A (#21 + #35 + #40): `/auto resume` in interactive line mode ---
    {
        let sb = Sandbox::new("s21-s35-goshdos-interactive-resume");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        let adv_count = sb.root.join("adv-count.txt");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "hardening-exec" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Entered hardening with all 9 open / 4 blocking findings preserved.",
                            0.0,
                        ),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        // Seed exact GoshDOS 2.3.4 state with `paused: true` so startup waits for explicit `/auto resume`!
        let mut s234 = exact_goshdos_234_state(&head);
        s234["paused"] = json!(true);
        sb.write_auto_state(&s234);
        sb.write_session_jsonl("goshdos-234-exact", "codex-cli", "default", "xhigh", &[]);

        let (_ok, out, err) = sb.run_cli_with_stdin(
            &["-continue", "-tools"],
            Some("/auto resume\n/exit\n"),
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
            ],
        );

        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        assert!(
            !turns
                .iter()
                .any(|t| !t["is_stage2"].as_bool().unwrap_or(false)),
            "REGRESSION CHECK #21: `/auto resume` MUST NEVER re-dispatch completed Stage 1!\nturns={turns:#?}\nout={out}\nerr={err}"
        );
        assert_eq!(
            turns
                .iter()
                .filter(|t| t["is_stage2"].as_bool().unwrap_or(false))
                .count(),
            1,
            "`/auto resume` MUST dispatch Stage 2 reconciliation exactly once!\nturns={turns:#?}\nout={out}\nerr={err}"
        );
        let adv_calls: usize = fs::read_to_string(&adv_count)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        assert!(
            adv_calls >= 2,
            "Must actually obtain missing audit-specific Opus approval (never fabricate approval!)\nadv_calls={adv_calls}\nerr={err}"
        );

        let st = sb.read_auto_state();
        // Verify ALL GoshDOS 2.3.4 state preserved (#35 & #40)!
        assert_eq!(st["auditsInTask"], 5, "Unique audit count must remain 5");
        assert_eq!(st["auditAttemptsInTask"], 5, "Audit attempts must remain 5");
        assert_eq!(st["auditRestartsInTask"], 1, "Audit restarts must remain 1");
        assert_eq!(
            st["archivedAuditAttempts"].as_array().map(|a| a.len()),
            Some(1),
            "Archived incomplete Neon attempt must be preserved"
        );
        assert_eq!(
            st["auditStage1Result"]["auditId"], "audit-1-5",
            "audit-1-5 Stage 1 record must be preserved"
        );
        assert_eq!(
            st["auditStage1Result"]["confirmedFindings"]
                .as_array()
                .map(|a| a.len()),
            Some(7),
            "All 7 confirmed Stage 1 findings preserved"
        );
        assert_eq!(
            st["auditStage1Result"]["suspectedFindings"]
                .as_array()
                .map(|a| a.len()),
            Some(1),
            "Suspected Stage 1 finding preserved"
        );
        assert_eq!(
            st["auditFindings"].as_array().map(|a| a.len()),
            Some(9),
            "All 9 open findings preserved"
        );
        let blocking_cnt = st["auditFindings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["blocking"] == true && f["resolved"] != true)
            .count();
        assert_eq!(blocking_cnt, 4, "All 4 blocking findings preserved");
        let spend = st["budgets"]["executor"]["meteredCostUsd"]
            .as_f64()
            .unwrap_or(0.0);
        assert!(
            (spend - 9.53484).abs() < 0.001,
            "Known $9.53484 metered task expenditure must be preserved with zero drift, got {spend}"
        );
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "Migrated GoshDOS state must automatically advance Stage 1 -> Stage 2 -> Hardening!\nstate={st:#?}"
        );
    }

    // --- Subtest B (#22): CLI `goshcoder auto resume` on exact 2.3.4 state ---
    {
        let sb = Sandbox::new("s22-goshdos-cli-auto-resume");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let adv_count = sb.root.join("adv-count.txt");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&exact_goshdos_234_state(&head));
        sb.write_session_jsonl("goshdos-234-cli", "codex-cli", "default", "xhigh", &[]);

        let (ok, out, err) = sb.run_cli(
            &["auto", "resume"],
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                (
                    "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                    adv_count.to_str().unwrap(),
                ),
            ],
        );
        assert!(
            ok,
            "CLI `goshcoder auto resume` failed:\nout={out}\nerr={err}"
        );
        let st = sb.read_auto_state();
        assert_eq!(
            st["phase"], "independent-audit-stage-2",
            "CLI `goshcoder auto resume` must obtain Opus approval and commit Stage 2!\nstate={st:#?}\nout={out}\nerr={err}"
        );
        assert!(
            st["pendingStageDispatch"].is_object()
                && st["pendingStageDispatch"]["dispatched"] == false,
            "CLI resume must stage durable PendingStageDispatch for next interactive run!"
        );
        assert_eq!(st["auditsInTask"], 5);
        assert_eq!(st["auditStage1Result"]["auditId"], "audit-1-5");
        assert!(
            (st["budgets"]["executor"]["meteredCostUsd"]
                .as_f64()
                .unwrap()
                - 9.53484)
                .abs()
                < 0.001
        );
    }

    // --- Subtest C (#23): Application restart (`goshcoder -continue`) reconciles automatically! ---
    {
        let sb = Sandbox::new("s23-goshdos-app-restart-continue");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let fake_claude = write_fake_claude_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");

        let server = MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if path.contains("/v1/systemone") || model.contains("jev") {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Hardening active after restart.", 0.0),
                );
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        });

        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "claude-code/opus", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "claude-code/opus",
                false,
            ))
            .unwrap(),
        );
        // Exact unpaused 2.3.4 state: launching `goshcoder -continue` automatically reconciles!
        sb.write_auto_state(&exact_goshdos_234_state(&head));
        sb.write_session_jsonl("goshdos-234-restart", "codex-cli", "default", "xhigh", &[]);

        let (_ok, out, err) = sb.run_cli_with_stdin(
            &["-continue", "-tools"],
            Some("/exit\n"),
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            ],
        );
        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        assert!(
            !turns
                .iter()
                .any(|t| !t["is_stage2"].as_bool().unwrap_or(false)),
            "Application restart (`goshcoder -continue`) MUST NOT re-dispatch Stage 1!\nturns={turns:#?}\nout={out}\nerr={err}"
        );
        assert_eq!(
            turns
                .iter()
                .filter(|t| t["is_stage2"].as_bool().unwrap_or(false))
                .count(),
            1,
            "Application restart must automatically dispatch Stage 2 exactly once!"
        );
        let st = sb.read_auto_state();
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "s23 app restart must advance Stage 1 -> Stage 2 -> Hardening!\nstate={st:#?}"
        );
        assert_eq!(st["auditsInTask"], 5);
    }
}

// ===========================================================================
// Scenarios #24, #25, #26, #27, #28:
// Context rotation during pending review, provider reassignment during
// incomplete Stage 1 vs after completed Stage 1, crash between result
// persistence and transition, crash between transition persistence and
// next-stage dispatch (`PendingStageDispatch` delivered exactly once!).
// ===========================================================================
#[test]
fn s24_s25_s26_s27_s28_context_rotation_reassignment_and_crash_recovery() {
    if !python_is_available() {
        return;
    }

    let server = MockServer::start(move |_m, path, req| {
        if path.contains("/v1/systemone") || path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs = req["messages"].to_string();
            if path.contains("/v1/systemone") || model.contains("jev") {
                return (
                    200,
                    "application/json".to_owned(),
                    vec![],
                    jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.0),
                );
            }
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), 0.0),
                );
            }
            if model == "opus-advisor" {
                if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2") {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Step 1 independent view.", 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Assessment\nOK\n\n6. Recommendation status\nproceed\n",
                        0.0,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Hardening acknowledgement.", 0.0),
            );
        }
        (
            200,
            "text/event-stream".to_owned(),
            vec![],
            sse_text_with_usage("m", "ok", 0.0),
        )
    });

    // --- #24: Context rotation during pending mandatory review preserves findings & completes review ---
    {
        let sb = Sandbox::new("s24-ctx-rotation-pending-review");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        // Write a brand-new rotated session (simulating context rotation while Stage 1 review was pending!)
        let mut s24 = exact_goshdos_234_state(&head);
        s24["stageState"] = json!("advisor-review-pending");
        sb.write_auto_state(&s24);
        sb.write_session_jsonl("rotated-session-2", "codex-cli", "default", "xhigh", &[]);

        let (ok, out, err) = sb.run_cli(
            &["auto", "resume"],
            &[("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap())],
        );
        assert!(ok, "s24 failed:\nout={out}\nerr={err}");
        let st = sb.read_auto_state();
        assert_eq!(st["phase"], "independent-audit-stage-2");
        assert_eq!(
            st["auditStage1Result"]["confirmedFindings"]
                .as_array()
                .map(|a| a.len()),
            Some(7)
        );
        assert!(st["auditStage1Result"]["advisorApproval"].is_object());
    }

    // --- #25: Provider reassignment during INCOMPLETE Stage 1 archives attempt & restarts isolated Stage 1 ---
    {
        let sb = Sandbox::new("s25-reassign-incomplete-s1");
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb.write_session_jsonl(
            "neon-incomplete",
            "omni",
            "google/gemini-neon",
            "xhigh",
            &[],
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-1",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit GoshDOS",
            "auditsInTask": 3,
            "auditAttemptsInTask": 3,
            "auditRestartsInTask": 0
        }));

        let (ok, out, err) = sb.run_cli(
            &["auto", "profile", "reapply"],
            &[("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap())],
        );
        assert!(ok, "s25 reapply failed:\nout={out}\nerr={err}");
        let st = sb.read_auto_state();
        assert_eq!(st["phase"], "independent-audit-stage-1");
        assert_eq!(
            st["auditsInTask"], 3,
            "Incomplete Stage 1 reassignment must NOT double-count unique cycles!"
        );
        assert_eq!(st["auditRestartsInTask"], 1, "Must record 1 restart");
        assert_eq!(
            st["archivedAuditAttempts"].as_array().map(|a| a.len()),
            Some(1)
        );
    }

    // --- #26: Provider reassignment AFTER COMPLETED Stage 1 preserves Stage 1 & uses new auditor for Stage 2! ---
    {
        let sb = Sandbox::new("s26-reassign-completed-s1");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        // Session still shows old Neon executor, while Stage 1 is ALREADY validly completed!
        sb.write_session_jsonl(
            "neon-completed-s1",
            "omni",
            "google/gemini-neon",
            "xhigh",
            &[],
        );
        sb.write_auto_state(&exact_goshdos_234_state(&head));

        let (ok, out, err) = sb.run_cli(
            &["auto", "profile", "reapply", "--resume"],
            &[("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap())],
        );
        assert!(ok, "s26 reapply failed:\nout={out}\nerr={err}");
        let st = sb.read_auto_state();
        assert_eq!(
            st["auditRestartsInTask"], 1,
            "Reassigning AFTER completed Stage 1 must NOT discard/restart Stage 1!\nstate={st:#?}\nout={out}\nerr={err}"
        );
        assert_eq!(st["auditsInTask"], 5);
        assert!(
            st["activeAudit"]["auditId"] == "audit-1-5"
                || st["auditStage1Result"]["auditId"] == "audit-1-5",
            "Completed Stage 1 `audit-1-5` must be preserved!"
        );
    }

    // --- #27: Crash between result persistence and transition -> recovers deterministically ---
    {
        let sb = Sandbox::new("s27-crash-after-result");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        let mut crashed = exact_goshdos_234_state(&head);
        crashed["stageState"] = json!("result-validated");
        sb.write_auto_state(&crashed);
        sb.write_session_jsonl("crash-27", "codex-cli", "default", "xhigh", &[]);

        let (_ok, _out, err) = sb.run_cli_with_stdin(
            &["-continue", "-tools"],
            Some("/exit\n"),
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            ],
        );
        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        assert_eq!(
            turns
                .iter()
                .filter(|t| !t["is_stage2"].as_bool().unwrap_or(false))
                .count(),
            0,
            "Crash recovery after result persistence must NEVER repeat Stage 1!\nturns={turns:#?}\nerr={err}"
        );
        assert_eq!(
            turns
                .iter()
                .filter(|t| t["is_stage2"].as_bool().unwrap_or(false))
                .count(),
            1,
            "Crash recovery must dispatch Stage 2 exactly once!"
        );
    }

    // --- #28: Crash between transition persistence and next-stage dispatch (`PendingStageDispatch`) ---
    {
        let sb = Sandbox::new("s28-crash-before-dispatch");
        let head = sb.git_head();
        sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
        let fake_codex = write_fake_codex_mcp(&sb);
        let codex_log = sb.root.join("codex.jsonl");
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "codex-cli/default",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        // Simulate exact crash AFTER Stage 1->2 transition committed on disk, BEFORE prompt dispatched!
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-2",
            "stageState": "transition-committed",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Crash between transition and dispatch",
            "auditsInTask": 5,
            "activeAudit": {
                "auditId": "audit-1-5",
                "stage": 2,
                "status": "in-progress",
                "startedAtMs": 1797156100000i64,
                "gitCommitAtAudit": head
            },
            "pendingStageDispatch": {
                "dispatchId": "disp-crash-recovery-stage2-unique",
                "transitionId": "tx-crash-recovery-s1-s2",
                "targetPhase": "independent-audit-stage-2",
                "targetProfile": "audit",
                "prompt": "[GoshCoder Auto Mode] STAGE 2 RECONCILIATION for audit-1-5 (UNIQUE_CRASH_MARKER_28).",
                "reason": "Stage 1 completed; awaiting Stage 2 dispatch",
                "createdAtMs": 1797156100000i64,
                "dispatched": false,
                "dispatchAttempts": 0
            }
        }));
        sb.write_session_jsonl("crash-28", "codex-cli", "default", "xhigh", &[]);

        let (_ok, _out, err) = sb.run_cli_with_stdin(
            &["-continue", "-tools"],
            Some("/exit\n"),
            &[
                ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
                ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            ],
        );
        let events = read_jsonl_log(&codex_log);
        let turns: Vec<&Value> = events.iter().filter(|e| e["event"] == "turn").collect();
        assert_eq!(
            turns.len(),
            1,
            "PendingStageDispatch must be delivered exactly once on recovery!\nturns={turns:#?}\nerr={err}"
        );
        assert!(
            turns[0]["prompt_head"]
                .as_str()
                .unwrap_or("")
                .contains("UNIQUE_CRASH_MARKER_28"),
            "Recovered dispatch must deliver the exact persisted PendingStageDispatch prompt!"
        );
        let st = sb.read_auto_state();
        assert!(
            st["lastDispatchedTransitionId"].is_string(),
            "Dispatched transition id must be recorded"
        );
        assert!(
            st["activeProfile"] == "hardening"
                && (st["phase"] == "hardening" || st["prePausePhase"] == "hardening"),
            "s28 recovered Stage 2 must proceed cleanly into Hardening!\nstate={st:#?}"
        );
    }
}

// ===========================================================================
// Scenarios #29, #30, #31, #32:
// Stage 2 with blocking findings -> Hardening; Stage 2 clean -> Sustained;
// Hardening with all exit gates satisfied (including mandatory hardening
// advisor approval) -> Sustained; Hardening with outstanding blocker -> refuses
// exit (negative control!).
// ===========================================================================
#[test]
fn s29_s30_s31_s32_stage2_and_hardening_exit_gates() {
    // --- #31 & #32: Hardening complete (all gates met -> Sustained) vs outstanding blocker (refuses exit!) ---
    let make_server = || {
        MockServer::start(move |_m, path, req| {
            if path.contains("/v1/systemone") || path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                let msgs = req["messages"].to_string();
                if path.contains("/v1/systemone") || model.contains("jev") {
                    // Even if Jev tries to retain hardening at 95%, deterministic policy exits when all gates are satisfied!
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_decision_json(req, "hardening", 0.95, 0.0),
                    );
                }
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), 0.0),
                    );
                }
                if model == "opus-advisor" {
                    if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2")
                    {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(
                                model,
                                "Step 1 independent view: hardening verified.",
                                0.0,
                            ),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nAll blocking findings resolved and verified.\n\n6. Recommendation status\nproceed\n",
                            0.0,
                        ),
                    );
                }
                if model == "hardening-exec" {
                    if msgs.contains("resolve_only_none") {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(
                                model,
                                "Still investigating F-01; blocker remains open.",
                                0.0,
                            ),
                        );
                    }
                    // Turn 1: run bash `sh tests.sh` + resolve F-01!
                    if !msgs.contains("all 12 kernel tests passed") {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_tool_calls_with_usage(
                                model,
                                &[
                                    ("tc-bash", "bash", json!({"command": "sh tests.sh"})),
                                    (
                                        "tc-res",
                                        "resolve_audit_findings",
                                        json!({
                                            "resolvedFindingIds": ["F-01"],
                                            "resolutionEvidence": "Fixed NVMe alignment bug in src/nvme.rs and verified with sh tests.sh.",
                                            "verificationSummary": "Ran sh tests.sh: all 12 kernel tests passed."
                                        }),
                                    ),
                                ],
                                0.0,
                            ),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Resolved F-01 and verified with passing sh tests.sh.",
                            0.0,
                        ),
                    );
                }
                if model == "sustained-exec" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Resumed sustained development after hardening.",
                            0.0,
                        ),
                    );
                }
            }
            (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage("m", "ok", 0.0),
            )
        })
    };

    // #31: Hardening completes with all exit gates satisfied -> mandatory hardening advisor -> Sustained!
    {
        let sb = Sandbox::new("s31-hardening-complete");
        let server = make_server();
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                true,
            ))
            .unwrap(),
        );
        sb.write_ralph_loop("goshdos-mission", 7, "paused", "prev-session");
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "hardening",
            "activeProfile": "hardening",
            "returnProfile": "sustained",
            "originalObjective": "Build GoshDOS NVMe stack",
            "auditsInTask": 1,
            "hardeningCyclesInTask": 1,
            "ralphMissionAuthorized": true,
            "ralphMissionName": "goshdos-mission",
            "ralphSuspendedForAudit": true,
            "auditFindings": [{
                "findingId": "F-01",
                "severity": "critical",
                "summary": "NVMe alignment bug",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:10",
                "requiredCorrectiveWork": "Fix alignment",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": true,
                "resolved": false,
                "recordedAtMs": 1797156020000i64
            }]
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-ralph",
                "-m",
                "omni/hardening-exec",
                "Resolve F-01 and verify.",
            ],
            &[],
        );
        let st = sb.read_auto_state();
        assert_eq!(
            st["phase"], "implementation",
            "Hardening with all exit gates met must obtain mandatory hardening advisor approval and return to sustained!\nstate={st:#?}\nstderr:\n{err}"
        );
        assert_eq!(st["activeProfile"], "sustained");
        assert!(
            st["hardeningAdvisorApproval"].is_object(),
            "Mandatory hardening advisor approval must be recorded!"
        );
        // Verify Ralph resumed at EXACT preserved iteration 7 (#33)!
        let ralph_st = sb.read_ralph_state("goshdos-mission");
        assert_eq!(ralph_st["status"], "active");
        assert_eq!(
            ralph_st["iteration"], 7,
            "Ralph MUST resume at exact preserved iteration 7 without reset or drift!\nralph={ralph_st:#?}"
        );
        assert_eq!(sb.list_ralph_loops(), vec!["goshdos-mission".to_owned()]);
    }

    // #32 (Negative control): Hardening with outstanding blocker MUST refuse exit to implementation!
    {
        let sb = Sandbox::new("s32-hardening-blocker-neg");
        let server = make_server();
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "hardening",
            "activeProfile": "hardening",
            "returnProfile": "sustained",
            "originalObjective": "Verify blocker blocks exit",
            "auditsInTask": 1,
            "hardeningCyclesInTask": 1,
            "auditFindings": [{
                "findingId": "F-01",
                "severity": "critical",
                "summary": "Unresolved critical blocker",
                "affectedComponents": ["src/nvme.rs"],
                "evidence": "src/nvme.rs:10",
                "requiredCorrectiveWork": "Fix alignment",
                "verificationRequirements": ["sh tests.sh"],
                "blocking": true,
                "resolved": false,
                "recordedAtMs": 1797156020000i64
            }]
        }));

        let (_ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "omni/hardening-exec",
                "resolve_only_none",
            ],
            &[],
        );
        let st = sb.read_auto_state();
        assert_ne!(
            st["phase"], "implementation",
            "NEGATIVE CONTROL #32: Hardening with open blocking finding F-01 MUST NOT exit to implementation!\nstate={st:#?}\nstderr:\n{err}"
        );
    }
}

// ===========================================================================
// Scenarios #33, #34, #36, #39:
// Ralph activates at iteration 1 when required and no prior loop exists (#34),
// Manual & Assisted Auto retain exact approval semantics (#36),
// Anti-audit-loop safeguards remain intact after recovery (#39).
// ===========================================================================
#[test]
fn s33_s34_s36_s39_ralph_activation_manual_assisted_and_anti_audit_loop() {
    let jev_calls = Arc::new(AtomicUsize::new(0));
    let jev_calls_s = Arc::clone(&jev_calls);
    let server = MockServer::start(move |_m, path, req| {
        if path.contains("/v1/systemone") || path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs = req["messages"].to_string();
            if path.contains("/v1/systemone") || model.contains("jev") {
                jev_calls_s.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    "application/json".to_owned(),
                    vec![],
                    jev_decision_json(req, "return_to_sustained", 0.95, 0.0),
                );
            }
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), 0.0),
                );
            }
            if model == "opus-advisor" {
                if msgs.contains("deliberately not been shown") && !msgs.contains("Step 2 of 2") {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Step 1 clean.", 0.0),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Assessment\nClean.\n\n6. Recommendation status\nproceed\n",
                        0.0,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Development step complete.", 0.0),
            );
        }
        (
            200,
            "text/event-stream".to_owned(),
            vec![],
            sse_text_with_usage("m", "ok", 0.0),
        )
    });

    // --- #34 & #39: Return to `sustained` when NO prior Ralph loop exists activates Ralph at iter 1
    // AND does NOT immediately trigger another audit (even after a docs-only commit)! ---
    {
        let sb = Sandbox::new("s34-s39-ralph-activate-and-anti-loop");
        let head = sb.git_head();
        write_omniroute(&sb, &server.addr);
        write_advisor_settings(&sb, "omni/opus-advisor", "strict");
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "full",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                true,
            ))
            .unwrap(),
        );
        sb.write_session_jsonl("s34-session", "omni", "google/gemini-neon", "xhigh", &[]);
        // Clean Stage 2 with NO existing `.ralph/` directory and `ralphMissionAuthorized: false`!
        let mut clean_s2_audit = json!({
            "auditId": "audit-1-1",
            "stage": 2,
            "status": "completed-clean",
            "startedAtMs": 1797156000000i64,
            "completedAtMs": 1797156020000i64,
            "scopeReviewed": ["src/nvme.rs"],
            "confirmedFindings": [],
            "suspectedFindings": [],
            "roadmapRecommendations": [],
            "requiresHardening": false,
            "submittedVia": "mcp-relay",
            "revisionNumber": 1,
            "advisorReviewCompleted": true,
            "gitCommitAtAudit": head
        });
        let clean_s2_hash = canonical_audit_content_hash(&clean_s2_audit);
        clean_s2_audit["contentHash"] = json!(clean_s2_hash);
        clean_s2_audit["advisorApproval"] = json!({
            "auditId": "audit-1-1",
            "stage": 2,
            "resultRevision": 1,
            "contentHash": clean_s2_hash,
            "advisorIdentity": "omni/opus-advisor",
            "consultationId": 1,
            "reviewPurpose": "audit-stage-2-review",
            "verdict": "proceed",
            "timestampMs": 1797156021000i64,
            "outstandingObjections": []
        });
        sb.write_auto_state(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "mode": "full",
            "phase": "independent-audit-stage-2",
            "activeProfile": "audit",
            "returnProfile": "sustained",
            "originalObjective": "Build GoshDOS filesystem",
            "auditsInTask": 1,
            "activeAudit": clean_s2_audit
        }));

        let (ok, out, err) = sb.run_cli(&["auto", "resume"], &[]);
        assert!(ok, "s34 auto resume failed:\nout={out}\nerr={err}");
        let st = sb.read_auto_state();
        assert_eq!(st["phase"], "implementation");
        assert_eq!(st["activeProfile"], "sustained");
        let loops = sb.list_ralph_loops();
        assert_eq!(
            loops.len(),
            1,
            "Sustained profile with ralphEnabled=true must activate exactly 1 Ralph loop when none existed!\nloops={loops:?}\nstate={st:#?}"
        );
        let rst = sb.read_ralph_state(&loops[0]);
        assert_eq!(rst["status"], "active");
        assert_eq!(
            rst["iteration"], 1,
            "Freshly activated Ralph loop must start at iteration 1 (never fabricate historical counts!)"
        );

        // #39: Commit a docs-only change and run a development turn -> must NOT re-trigger audit!
        let _ = sb.git_commit_file(
            "README.md",
            "# GoshDOS\nUpdated docs.\n",
            "docs: update README",
        );
        let (_ok2, _out2, err2) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-m",
                "omni/sustained-exec",
                "Continue implementing scheduler.",
            ],
            &[],
        );
        let st2 = sb.read_auto_state();
        assert_eq!(
            st2["phase"], "implementation",
            "Anti-audit-loop #39: docs-only commit and normal dev turn after recovery must NOT immediately re-audit!\nstate={st2:#?}\nstderr:\n{err2}"
        );
        assert_eq!(st2["auditsInTask"], 1);
    }

    // --- #36: Manual mode makes 0 Jev calls; Assisted mode stages pending transition until `/auto approve` ---
    {
        let sb_man = Sandbox::new("s36-manual-zero-jev");
        write_omniroute(&sb_man, &server.addr);
        sb_man.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "manual",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        let before_jev = jev_calls.load(Ordering::SeqCst);
        let (ok, _out, err) =
            sb_man.run_cli(&["run", "-m", "omni/sustained-exec", "Hello manual."], &[]);
        assert!(ok, "manual mode failed: {err}");
        assert_eq!(
            jev_calls.load(Ordering::SeqCst),
            before_jev,
            "Manual mode MUST make 0 Jev calls!"
        );

        // Assisted mode on completed Stage 1 stages pending transition and waits for `/auto approve`!
        let sb_ass = Sandbox::new("s36-assisted-approval-gate");
        let head = sb_ass.git_head();
        write_omniroute(&sb_ass, &server.addr);
        write_advisor_settings(&sb_ass, "omni/opus-advisor", "strict");
        sb_ass.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&auto_config_json(
                &server.addr,
                "assisted",
                "omni/google/gemini-neon",
                "omni/opus-advisor",
                false,
            ))
            .unwrap(),
        );
        sb_ass.write_session_jsonl("s36-assisted", "omni", "google/gemini-neon", "xhigh", &[]);
        let mut ass_state = exact_goshdos_234_state(&head);
        ass_state["mode"] = json!("assisted");
        let ass_s1_hash = canonical_audit_content_hash(&ass_state["activeAudit"]);
        ass_state["activeAudit"]["contentHash"] = json!(ass_s1_hash);
        ass_state["activeAudit"]["advisorReviewCompleted"] = json!(true);
        ass_state["activeAudit"]["advisorApproval"] = json!({
            "auditId": "audit-1-5",
            "stage": 1,
            "resultRevision": 1,
            "contentHash": ass_s1_hash,
            "advisorIdentity": "omni/opus-advisor",
            "consultationId": 1,
            "reviewPurpose": "audit-stage-1-review",
            "verdict": "proceed",
            "timestampMs": 1797156020000i64,
            "outstandingObjections": []
        });
        sb_ass.write_auto_state(&ass_state);

        let (ok_r, out_r, err_r) = sb_ass.run_cli(&["auto", "resume"], &[]);
        assert!(ok_r, "assisted resume failed:\nout={out_r}\nerr={err_r}");
        let st_before_approve = sb_ass.read_auto_state();
        assert_eq!(
            st_before_approve["phase"], "independent-audit-stage-1",
            "Assisted Auto MUST NOT auto-advance without explicit `/auto approve`!\nstate={st_before_approve:#?}"
        );
        assert!(
            st_before_approve["pendingTransition"].is_object(),
            "Assisted Auto MUST stage pendingTransition for user approval!"
        );

        let (ok_a, out_a, err_a) = sb_ass.run_cli(&["auto", "approve"], &[]);
        assert!(ok_a, "assisted approve failed:\nout={out_a}\nerr={err_a}");
        let st_after_approve = sb_ass.read_auto_state();
        assert_eq!(
            st_after_approve["phase"], "independent-audit-stage-2",
            "Assisted `/auto approve` MUST commit deterministic Stage 1 -> Stage 2 transition!\nstate={st_after_approve:#?}"
        );
    }
}

// ===========================================================================
// Section 19: Complete 23-step Compiled-Binary End-to-End Lifecycle Acceptance
// Scenario (zero manual intervention across Neon 429 -> reassign Astra ->
// Stage 1 MCP relay 7 confirmed + 1 suspected + 4 blocking -> Opus review ->
// Jev 94% Stage 1 retention overridden -> Stage 2 -> Hardening -> resolve all
// 4 blocking + fresh verification -> mandatory hardening advisor approval ->
// return to Sustained -> Ralph resumes at exact preserved iteration ->
// productive development -> no immediate re-audit!).
// ===========================================================================
#[test]
fn e2e_23_step_full_production_lifecycle_acceptance_scenario() {
    if !python_is_available() {
        return;
    }

    let sb = Sandbox::new("e2e-23-step-acceptance");
    sb.write_codex_config("model = \"gpt-6.3-astra\"\n");
    let fake_codex = write_fake_codex_mcp(&sb);
    let fake_claude = write_fake_claude_mcp(&sb);
    let codex_log = sb.root.join("codex.jsonl");
    let adv_count = sb.root.join("adv-count.txt");

    let neon_429_count = Arc::new(AtomicUsize::new(0));
    let neon_429_s = Arc::clone(&neon_429_count);
    let jev_calls = Arc::new(AtomicUsize::new(0));
    let jev_calls_s = Arc::clone(&jev_calls);
    let sustained_turns = Arc::new(AtomicUsize::new(0));
    let sustained_turns_s = Arc::clone(&sustained_turns);

    let server = MockServer::start(move |_m, path, req| {
        if path.contains("/v1/systemone") || path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs = req["messages"].to_string();
            if path.contains("/v1/systemone") || model.contains("jev") {
                jev_calls_s.fetch_add(1, Ordering::SeqCst);
                // Step 12: Jev retains Stage 1 at 94% confidence!
                return (
                    200,
                    "application/json".to_owned(),
                    vec![],
                    jev_decision_json(req, "independent-audit-stage-1", 0.94, 0.002),
                );
            }
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), 0.001),
                );
            }
            if model == "google/gemini-neon" {
                // Step 4: Simulated HTTP 429 exhaustion on Gemini Neon!
                neon_429_s.fetch_add(1, Ordering::SeqCst);
                return (
                    429,
                    "application/json".to_owned(),
                    vec![("Retry-After".to_owned(), "0".to_owned())],
                    "{\"error\":{\"message\":\"Gemini Neon quota exhausted\"}}".to_owned(),
                );
            }
            if model == "hardening-exec" {
                // Steps 16-18: Run fresh passing checks (`sh tests.sh`) & resolve all 4 blocking findings!
                if !msgs.contains("all 12 kernel tests passed") {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_tool_calls_with_usage(
                            model,
                            &[
                                ("tc-e2e-bash", "bash", json!({"command": "sh tests.sh"})),
                                (
                                    "tc-e2e-res",
                                    "resolve_audit_findings",
                                    json!({
                                        "resolvedFindingIds": ["F-01", "F-02", "F-03", "F-04"],
                                        "resolutionEvidence": "Fixed all 4 blocking NVMe defects in src/nvme.rs and verified with sh tests.sh.",
                                        "verificationSummary": "Ran sh tests.sh: all 12 kernel tests passed."
                                    }),
                                ),
                            ],
                            0.02,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "All 4 blocking findings F-01..F-04 resolved and verified via sh tests.sh.",
                        0.01,
                    ),
                );
            }
            if model == "sustained-exec" {
                let st_n = sustained_turns_s.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        &format!("Productive sustained GoshDOS development turn #{st_n} complete."),
                        0.01,
                    ),
                );
            }
        }
        (
            200,
            "text/event-stream".to_owned(),
            vec![],
            sse_text_with_usage("m", "ok", 0.0),
        )
    });

    write_omniroute(&sb, &server.addr);
    write_advisor_settings(&sb, "claude-code/opus", "strict");

    // Step 1-3: Start sustained mission with active Ralph at iteration 4, suspend Ralph for
    // independent audit, and start Stage 1 on Gemini Neon!
    let mut cfg_neon = auto_config_json(
        &server.addr,
        "full",
        "omni/google/gemini-neon",
        "claude-code/opus",
        true,
    );
    cfg_neon["rateLimitRecovery"]["maxRetries"] = json!(1);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&cfg_neon).unwrap(),
    );
    sb.write_ralph_loop("goshdos-core", 4, "paused", "e2e-initial");
    sb.write_session_jsonl("e2e-neon-s1", "omni", "google/gemini-neon", "xhigh", &[]);
    sb.write_auto_state(&json!({
        "schemaVersion": 1,
        "taskId": 1,
        "mode": "full",
        "phase": "independent-audit-stage-1",
        "activeProfile": "audit",
        "returnProfile": "sustained",
        "originalObjective": "Build and harden GoshDOS x86_64 kernel",
        "auditsInTask": 1,
        "auditAttemptsInTask": 1,
        "auditRestartsInTask": 0,
        "ralphMissionAuthorized": true,
        "ralphMissionName": "goshdos-core",
        "ralphSuspendedForAudit": true,
        "budgets": {
            "executor": {
                "calls": 10,
                "inputTokens": 50000,
                "outputTokens": 4000,
                "meteredCostUsd": 9.53484,
                "isSubscriptionOrAgent": false
            },
            "byModel": {
                "openrouter/google/gemini-neon": {
                    "provider": "openrouter",
                    "model": "google/gemini-neon",
                    "roles": ["Executor"],
                    "calls": 10,
                    "inputTokens": 50000,
                    "outputTokens": 4000,
                    "meteredCostUsd": 9.53484,
                    "unknownCostCalls": 0
                }
            }
        }
    }));

    // Step 4-5: Run Stage 1 on Gemini Neon -> hits simulated HTTP 429 exhaustion -> incomplete audit preserved!
    let (ok_neon, _out_neon, _err_neon) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-continue",
            "-tools",
            "Begin Stage 1 independent audit on Neon.",
        ],
        &[("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap())],
    );
    assert!(
        !ok_neon,
        "Neon HTTP 429 exhaustion should fail without silent fallback"
    );
    assert!(neon_429_count.load(Ordering::SeqCst) >= 1);
    let st_after_429 = sb.read_auto_state();
    assert_eq!(st_after_429["phase"], "paused");
    assert_eq!(st_after_429["prePausePhase"], "independent-audit-stage-1");
    assert_eq!(st_after_429["auditsInTask"], 1);

    // Step 6-8: Reassign audit executor to Codex Astra (`codex-cli/default`, ChatGPT `agent-login` pin),
    // validate agent-login, archive incomplete Neon attempt, restart Stage 1 safely!
    let cfg_astra = auto_config_json(
        &server.addr,
        "full",
        "codex-cli/default",
        "claude-code/opus",
        true,
    );
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&cfg_astra).unwrap(),
    );

    let (ok_reapply, out_reapply, err_reapply) = sb.run_cli(
        &["auto", "profile", "reapply", "--resume"],
        &[
            ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
            ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
        ],
    );
    assert!(
        ok_reapply,
        "Step 6-8 profile reapply failed:\nout={out_reapply}\nerr={err_reapply}"
    );
    let st_after_reapply = sb.read_auto_state();
    assert_eq!(
        st_after_reapply["auditsInTask"], 1,
        "Reassignment must NOT increment unique audit cycles"
    );
    assert_eq!(
        st_after_reapply["auditRestartsInTask"], 1,
        "Must record 1 restart"
    );
    assert_eq!(
        st_after_reapply["archivedAuditAttempts"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );

    // Steps 9-22: Run Full Auto from Stage 1 ALL THE WAY THROUGH Stage 2 -> Hardening ->
    // Mandatory Hardening Advisor Approval -> Sustained Development -> Ralph Resumed at Iteration 4 ->
    // Productive Development — COMPLETELY AUTONOMOUSLY WITH ZERO MANUAL INTERVENTION!
    let (_ok_e2e, _out_e2e, err_e2e) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-continue",
            "-tools",
            "-ralph",
            "Execute Stage 1 independent audit on Codex Astra.",
        ],
        &[
            ("GOSHCODER_CODEX_BIN", fake_codex.to_str().unwrap()),
            ("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap()),
            ("FAKE_CODEX_LOG", codex_log.to_str().unwrap()),
            (
                "FAKE_CLAUDE_ADVISOR_COUNT_FILE",
                adv_count.to_str().unwrap(),
            ),
            ("FAKE_CODEX_MODE", "stage1_confirmed_then_stage2_blocking"),
        ],
    );

    let st_final = sb.read_auto_state();
    let codex_events = read_jsonl_log(&codex_log);
    let codex_turns: Vec<&Value> = codex_events
        .iter()
        .filter(|e| e["event"] == "turn")
        .collect();

    // Verify exact dispatch counts: 1 Stage 1 + 1 Stage 2 on Codex Astra (ZERO duplicates!)
    assert_eq!(
        codex_turns
            .iter()
            .filter(|t| !t["is_stage2"].as_bool().unwrap_or(false))
            .count(),
        1,
        "E2E Step 9: Stage 1 must run exactly once on Astra!\nturns={codex_turns:#?}\nstderr:\n{err_e2e}"
    );
    assert_eq!(
        codex_turns
            .iter()
            .filter(|t| t["is_stage2"].as_bool().unwrap_or(false))
            .count(),
        1,
        "E2E Step 14-15: Stage 2 must run exactly once on Astra!\nturns={codex_turns:#?}\nstderr:\n{err_e2e}"
    );
    // Verify Opus advisor consulted for Stage 1, Stage 2, AND Hardening exit (>= 3 consultations)!
    let total_adv: usize = fs::read_to_string(&adv_count)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    assert!(
        total_adv >= 3,
        "E2E Steps 11, 15, 19: Opus advisor must review Stage 1, Stage 2, and Hardening (got {total_adv})\nstderr:\n{err_e2e}"
    );
    // Verify reconciled audit evidence & 7 confirmed + 1 suspected findings preserved!
    assert_eq!(
        st_final["lastAuditResult"]["confirmedFindings"]
            .as_array()
            .map(|a| a.len()),
        Some(7)
    );
    assert_eq!(
        st_final["lastAuditResult"]["suspectedFindings"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );
    assert_eq!(
        st_final["auditFindings"].as_array().map(|a| a.len()),
        Some(7)
    );
    // Verify all 4 blocking findings resolved
    let remaining_blocking = st_final["auditFindings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["blocking"] == true && f["resolved"] != true)
        .count();
    assert_eq!(
        remaining_blocking, 0,
        "E2E Step 17: All 4 blocking findings must be resolved!"
    );
    // Verify Hardening advisor approval persisted
    assert!(st_final["hardeningAdvisorApproval"].is_object());
    // Verify returned automatically to Sustained Development (Step 20)!
    assert_eq!(
        st_final["phase"], "implementation",
        "E2E Step 20: Must automatically return to sustained development!\nstate={st_final:#?}\nstderr:\n{err_e2e}"
    );
    assert_eq!(st_final["activeProfile"], "sustained");
    // Verify unique audit count remained 1 (Stage 2 + Neon reassignment never inflated it!)
    assert_eq!(st_final["auditsInTask"], 1);
    assert_eq!(st_final["auditRestartsInTask"], 1);
    assert_eq!(
        st_final["archivedAuditAttempts"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );
    // Verify Ralph resumed at exact preserved iteration 4 with no duplicate loop (Step 21)!
    let ralph_final = sb.read_ralph_state("goshdos-core");
    assert_eq!(ralph_final["status"], "active");
    assert_eq!(ralph_final["iteration"], 4);
    assert_eq!(sb.list_ralph_loops(), vec!["goshdos-core".to_owned()]);
    // Verify task expenditure preserved ($9.53484 + small metered test spend, never reset!)
    let final_cost = st_final["budgets"]["executor"]["meteredCostUsd"]
        .as_f64()
        .unwrap_or(0.0);
    assert!(
        (9.53484..10.0).contains(&final_cost),
        "E2E budget preservation failed: expected ~9.53484 + test spend, got {final_cost}"
    );
    // Verify Step 22-23: Productive development continues AND another audit does NOT immediately trigger!
    assert!(
        sustained_turns.load(Ordering::SeqCst) >= 1,
        "E2E Step 22: Sustained development turn must execute"
    );
    let (_ok_dev, _out_dev, err_dev) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-continue",
            "-m",
            "omni/sustained-exec",
            "Implement next GoshDOS syscall.",
        ],
        &[("GOSHCODER_CLAUDE_BIN", fake_claude.to_str().unwrap())],
    );
    let st_post_dev = sb.read_auto_state();
    assert_eq!(
        st_post_dev["phase"], "implementation",
        "E2E Step 23: Another audit MUST NOT immediately trigger after hardening!\nstate={st_post_dev:#?}\nstderr:\n{err_dev}"
    );
    assert_eq!(st_post_dev["auditsInTask"], 1);
}
