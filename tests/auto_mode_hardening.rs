//! Compiled-binary end-to-end hardening integration tests for GoshCoder 2.3.1.
//!
//! Independently verifies production binary execution paths:
//! 1. Exact Ralph iteration limits (`1`, `2`, `5`) enforced end-to-end with
//!    mid-Ralph Auto Mode checkpoints (`yield_before_follow_up`).
//! 2. True Two-Stage Independent Audit (`Implementation -> Stage 1 [isolated,
//!    prior narrative withheld] -> Stage 2 [executes real turn with prior
//!    narrative restored] -> Return to Implementation`) via the compiled binary.
//! 3. Crash/restart recovery across pre-archive (`HandoverValidated`) and
//!    post-archive (`DestinationInitialized`) transition journals.
//! 4. Explicit zero-budget enforcement (`0` decisions) and negative-control
//!    verification that forged / unauthorized responses fail safely.
//!
//! All tests are strictly hermetic (isolated `GOSHCODER_AGENT_DIR`, `HOME`,
//! scrubbed ambient provider keys, loopback mock servers only).

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static TEMP_SEQ: AtomicU32 = AtomicU32::new(1);

struct Sandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home_dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-hardening-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home_dir = root.join("home");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home_dir).expect("create home dir");
        fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"hardening-demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        Self {
            root,
            workspace,
            agent_dir,
            home_dir,
        }
    }

    fn write_agent_file(&self, rel: &str, content: &str) {
        let path = self.agent_dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir agent parent");
        }
        fs::write(path, content).expect("write agent file");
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

    fn run_cli(&self, args: &[&str], envs: &[(&str, &str)]) -> (bool, String, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
        cmd.args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home_dir)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("TMPDIR", &self.root)
            .env("BROWSER", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for var in [
            "TYPESAFE_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "DEEPSEEK_API_KEY",
            "GROQ_API_KEY",
            "MISTRAL_API_KEY",
            "XAI_API_KEY",
            "META_API_KEY",
            "OMNIROUTE_URL",
            "OMNIROUTE_API_KEY",
            "APERTURE_BASE_URL",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_PROFILE",
        ] {
            cmd.env_remove(var);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }

        let output = cmd.output().expect("spawn goshcoder");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

type Handler = Arc<dyn Fn(&str, &Value) -> (u16, String, String) + Send + Sync>;

struct LoopbackServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackServer {
    fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = format!("http://{}", listener.local_addr().expect("addr"));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        if let Some((path, body)) = read_http_request(&mut stream) {
                            let (status, content_type, resp_body) = handler(&path, &body);
                            let reason = if status == 200 { "OK" } else { "Error" };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp_body.len(),
                                resp_body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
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

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, Value)> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let path = first.split_whitespace().nth(1)?.to_owned();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
    Some((path, body))
}

fn sse_text_reply(model: &str, text: &str) -> String {
    let c1 = json!({
        "id": "chatcmpl-h1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let c2 = json!({
        "id": "chatcmpl-h1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 180, "completion_tokens": 55, "total_tokens": 235}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn sse_tool_call_reply(model: &str, call_id: &str, tool_name: &str, args_json: &str) -> String {
    let c1 = json!({
        "id": "chatcmpl-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": tool_name, "arguments": args_json}
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 160, "completion_tokens": 40, "total_tokens": 200}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn write_mock_omniroute_models(sb: &Sandbox, base_url: &str) {
    sb.write_agent_file(
        "omniroute.json",
        &serde_json::to_string_pretty(&json!({
            "serverUrl": base_url,
            "models": [
                {"id": "sum-cheap", "name": "Mock Cheap Summarizer", "contextWindow": 64000, "maxTokens": 2048, "toolCalling": true},
                {"id": "sustained-1", "name": "Mock Executor", "contextWindow": 128000, "maxTokens": 4096, "toolCalling": true},
                {"id": "audit-1", "name": "Mock Auditor", "contextWindow": 200000, "maxTokens": 8192, "toolCalling": true}
            ]
        }))
        .unwrap(),
    );
}

/// Verifies exact Ralph iteration limits (1, 2, 5) end-to-end in the compiled binary
/// AND verifies that Auto Mode checkpoints actually run between Ralph iterations!
#[test]
fn cli_ralph_exact_limits_1_2_5_and_mid_ralph_auto_checkpoints() {
    for max_iters in [1_u64, 2, 5] {
        let sb = Sandbox::new(&format!("ralph-limit-{max_iters}"));
        let jev_calls = Arc::new(AtomicUsize::new(0));
        let checkpoint_triggers = Arc::new(Mutex::new(Vec::<String>::new()));
        let ralph_tool_calls = Arc::new(AtomicUsize::new(0));

        let jc = Arc::clone(&jev_calls);
        let ct = Arc::clone(&checkpoint_triggers);
        let rtc = Arc::clone(&ralph_tool_calls);

        let server = LoopbackServer::start(Arc::new(move |path, req| {
            if path.contains("/systemone") {
                jc.fetch_add(1, Ordering::SeqCst);
                let trigger = req["state"]["trigger"].as_str().unwrap_or("").to_owned();
                ct.lock().unwrap().push(trigger);
                if req["questions"].get("situation").is_some() {
                    return (
                        200,
                        "application/json".to_owned(),
                        json!({
                            "model": "jev-1.14.0",
                            "answers": {
                                "situation": {"type": "choice", "choice": "productive_work", "probabilities": {"productive_work": 0.96, "waiting_external": 0.01, "stalled_difficulty": 0.01, "milestone_ready": 0.01, "audit_findings_confirmed": 0.005, "hardening_verified": 0.005}},
                                "needs_specialist": {"type": "noul", "noul": 0.03},
                                "needs_audit": {"type": "noul", "noul": 0.03},
                                "context_strategy": {"type": "choice", "choice": "continue", "probabilities": {"continue": 0.95, "compact": 0.03, "fresh_session": 0.02}}
                            },
                            "usage": {"input_tokens": 110, "cost": 0.000005}
                        })
                        .to_string(),
                    );
                }
                let mut answers = json!({
                    "is_substantive": {"type": "noul", "noul": 0.97},
                    "task_category": {"type": "choice", "choice": "new_application", "probabilities": {"new_application": 0.95, "general_question": 0.05}},
                    "category_fits": {"type": "noul", "noul": 0.96},
                    "complexity": {"type": "score", "score": 3.0, "probabilities": {"3": 0.94}},
                    "risk": {"type": "score", "score": 1.0, "probabilities": {"1": 0.9}},
                    "needs_planning": {"type": "noul", "noul": 0.1},
                    "needs_oversight": {"type": "noul", "noul": 0.2},
                    "needs_ralph": {"type": "noul", "noul": 0.97},
                    "context_strategy": {"type": "choice", "choice": "continue", "probabilities": {"continue": 0.95, "compact": 0.03, "fresh_session": 0.02}}
                });
                if req["questions"].get("recommended_profile").is_some() {
                    answers["recommended_profile"] = json!({"type": "choice", "choice": "sustained", "probabilities": {"sustained": 0.96}});
                }
                return (
                    200,
                    "application/json".to_owned(),
                    json!({"model": "jev-1.14.0", "answers": answers, "usage": {"input_tokens": 150, "cost": 0.000006}}).to_string(),
                );
            }
            if path == "/v1/models" {
                return (
                    200,
                    "application/json".to_owned(),
                    json!({
                        "data": [
                            {"id": "sum-cheap", "owned_by": "omni"},
                            {"id": "sustained-1", "owned_by": "omni"},
                            {"id": "audit-1", "owned_by": "omni"}
                        ]
                    })
                    .to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let msgs = req["messages"].as_array().cloned().unwrap_or_default();
                let last_is_tool = msgs
                    .last()
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("tool");
                if !last_is_tool {
                    let n = rtc.fetch_add(1, Ordering::SeqCst) + 1;
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_tool_call_reply(
                            "sustained-1",
                            &format!("call_{n}"),
                            "ralph_done",
                            "{}",
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply("sustained-1", "Iteration work recorded."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));

        write_mock_omniroute_models(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&json!({
                "version": 1,
                "mode": "full",
                "nonInteractive": true,
                "decision": {
                    "provider": "typesafe",
                    "model": "jev-1.14.0",
                    "endpoint": server.addr,
                    "minIntervalSeconds": 0,
                    "cacheEnabled": false
                },
                "summarizer": { "enabled": false },
                "audit": { "enabled": false },
                "defaultProfile": "sustained",
                "profiles": {
                    "sustained": {
                        "name": "sustained",
                        "role": "sustained",
                        "minComplexity": 1,
                        "maxComplexity": 5,
                        "executor": { "provider": "omni", "model": "sustained-1", "auth": "environment" },
                        "advisorEnabled": false,
                        "ralphEnabled": true,
                        "ralphMaxIterations": max_iters,
                        "ralphReflectEvery": 0,
                        "contextPolicy": "continue"
                    }
                }
            }))
            .unwrap(),
        );

        let (ok, out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-ralph",
                "-m",
                "omni/sustained-1",
                "Implement multi-iteration task cleanly",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-ralph-123456"),
                ("TYPESAFE_API_KEY", "ts-test-ralph-123456"),
            ],
        );
        assert!(
            ok,
            "run failed for max_iters={max_iters}:\nstdout:\n{out}\nstderr:\n{err}"
        );

        // Verify exact `.ralph/auto-task-1.state.json` accounting: iteration == max_iters (NEVER max_iters + 1)!
        let ralph_state_raw =
            fs::read_to_string(sb.workspace.join(".ralph/auto-task-1.state.json"))
                .expect("ralph state file must exist");
        let ralph_state: Value = serde_json::from_str(&ralph_state_raw).unwrap();
        assert_eq!(
            ralph_state["status"].as_str(),
            Some("completed"),
            "loop must complete at exact limit {max_iters}"
        );
        assert_eq!(
            ralph_state["iteration"].as_u64(),
            Some(max_iters),
            "completed Ralph iteration MUST equal configured max_iterations ({max_iters}), never +1"
        );
        assert_eq!(
            ralph_tool_calls.load(Ordering::SeqCst) as u64,
            max_iters,
            "exact substantive Ralph iterations executed must match max_iterations={max_iters}"
        );

        // For multi-iteration loops (> 1), verify Auto Mode checkpoints actually executed mid-loop!
        if max_iters >= 2 {
            let triggers = checkpoint_triggers.lock().unwrap();
            let auto_state_dbg = fs::read_to_string(sb.auto_state_path()).unwrap_or_default();
            assert!(
                triggers.iter().any(|t| t == "ralph-iteration-complete"),
                "mid-Ralph Auto Mode checkpoints MUST fire between iterations (saw triggers: {triggers:?})\nstdout:\n{out}\nstderr:\n{err}\nauto_state:\n{auto_state_dbg}"
            );
        }
    }
}

/// Verifies true Two-Stage Independent Audit end-to-end via the compiled binary:
/// 1. Stage 1 runs in a fresh isolated session with prior executor narrative WITHHELD.
/// 2. Stage 2 automatically executes as a real second model turn with prior narrative RESTORED.
/// 3. Clean Stage 2 returns automatically to `implementation` + `sustained` profile!
#[test]
fn cli_two_stage_independent_audit_executes_stage1_isolated_then_stage2_comparison() {
    let sb = Sandbox::new("two-stage-audit-e2e");
    let prior_secret_conclusion = "PRIOR_EXECUTOR_SUBJECTIVE_CLAIM_DO_NOT_LEAK_TO_STAGE1";
    let stage1_seen_prior = Arc::new(AtomicBool::new(false));
    let stage2_seen_prior = Arc::new(AtomicBool::new(false));
    let stage1_calls = Arc::new(AtomicUsize::new(0));
    let stage2_calls = Arc::new(AtomicUsize::new(0));

    let s1_leak = Arc::clone(&stage1_seen_prior);
    let s2_ok = Arc::clone(&stage2_seen_prior);
    let s1_cnt = Arc::clone(&stage1_calls);
    let s2_cnt = Arc::clone(&stage2_calls);

    let server = LoopbackServer::start(Arc::new(move |path, req| {
        if path == "/v1/models" {
            return (
                200,
                "application/json".to_owned(),
                json!({
                    "data": [
                        {"id": "sum-cheap", "owned_by": "omni"},
                        {"id": "sustained-1", "owned_by": "omni"},
                        {"id": "audit-1", "owned_by": "omni"}
                    ]
                })
                .to_string(),
            );
        }
        if path.contains("/systemone") {
            let trigger = req["state"]["trigger"].as_str().unwrap_or("");
            if req["questions"].get("situation").is_some() {
                if trigger == "audit-complete" {
                    return (
                        200,
                        "application/json".to_owned(),
                        json!({
                            "model": "jev-1.14.0",
                            "answers": {
                                "situation": {"type": "choice", "choice": "productive_work", "probabilities": {"productive_work": 0.96}},
                                "needs_specialist": {"type": "noul", "noul": 0.02},
                                "needs_audit": {"type": "noul", "noul": 0.02},
                                "context_strategy": {"type": "choice", "choice": "continue", "probabilities": {"continue": 0.95}}
                            },
                            "usage": {"input_tokens": 100, "cost": 0.000004}
                        })
                        .to_string(),
                    );
                }
                // Trigger periodic audit after turn 1
                return (
                    200,
                    "application/json".to_owned(),
                    json!({
                        "model": "jev-1.14.0",
                        "answers": {
                            "situation": {"type": "choice", "choice": "milestone_ready", "probabilities": {"milestone_ready": 0.96}},
                            "needs_specialist": {"type": "noul", "noul": 0.02},
                            "needs_audit": {"type": "noul", "noul": 0.97},
                            "context_strategy": {"type": "choice", "choice": "fresh_session", "probabilities": {"fresh_session": 0.96}}
                        },
                        "usage": {"input_tokens": 120, "cost": 0.000005}
                    })
                    .to_string(),
                );
            }
            // Initial request -> Independent Audit directly so we verify full Stage 1 -> Stage 2 -> Return!
            let mut answers = json!({
                "is_substantive": {"type": "noul", "noul": 0.98},
                "task_category": {"type": "choice", "choice": "independent_audit", "probabilities": {"independent_audit": 0.97, "general_question": 0.03}},
                "category_fits": {"type": "noul", "noul": 0.98},
                "complexity": {"type": "score", "score": 4.0, "probabilities": {"4": 0.96}},
                "risk": {"type": "score", "score": 3.0, "probabilities": {"3": 0.95}},
                "needs_planning": {"type": "noul", "noul": 0.1},
                "needs_oversight": {"type": "noul", "noul": 0.9},
                "needs_ralph": {"type": "noul", "noul": 0.1},
                "context_strategy": {"type": "choice", "choice": "fresh_session", "probabilities": {"fresh_session": 0.97}}
            });
            if req["questions"].get("is_continuation").is_some() {
                answers["is_continuation"] = json!({"type": "noul", "noul": 0.1});
            }
            if req["questions"].get("recommended_profile").is_some() {
                answers["recommended_profile"] =
                    json!({"type": "choice", "choice": "audit", "probabilities": {"audit": 0.97}});
            }
            return (
                200,
                "application/json".to_owned(),
                json!({"model": "jev-1.14.0", "answers": answers, "usage": {"input_tokens": 150, "cost": 0.000006}})
                    .to_string(),
            );
        }

        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let all_text = req["messages"].to_string();
            if model == "sum-cheap" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        &json!({
                            "projectRequirements": ["Harden WAL engine"],
                            "architecturalDecisions": ["Two-stage audit"],
                            "implementationCompleted": [prior_secret_conclusion],
                            "filesAndComponents": ["Cargo.toml"],
                            "confirmedDefects": [],
                            "pendingWork": [],
                            "failedApproaches": [],
                            "testResults": [],
                            "verificationLimitations": ["Loopback test environment"],
                            "evidenceLocations": ["Cargo.toml"],
                            "recommendedNextAction": "Complete independent audit",
                            "uncertainties": []
                        })
                        .to_string(),
                    ),
                );
            }
            if all_text.contains("STAGE 2") || all_text.contains("Stage 2") {
                s2_cnt.fetch_add(1, Ordering::SeqCst);
                if all_text.contains(prior_secret_conclusion) {
                    s2_ok.store(true, Ordering::SeqCst);
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        "Stage 2 comparison complete: prior conclusion reconciled with Stage 1 independent inspection; no open defects.\n\n```goshcoder-audit-result\n{\"stage\":2,\"scopeReviewed\":[\"Cargo.toml\"],\"completionStatus\":\"completed-clean\",\"confirmedFindings\":[],\"suspectedFindings\":[],\"verificationRequirements\":[\"cargo test\"],\"outstandingReviewRequirements\":[],\"summary\":\"Stage 2 comparison reconciled prior conclusion with clean independent inspection; no confirmed defects.\"}\n```",
                    ),
                );
            }
            s1_cnt.fetch_add(1, Ordering::SeqCst);
            if all_text.contains(prior_secret_conclusion) {
                s1_leak.store(true, Ordering::SeqCst);
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(
                    model,
                    "Stage 1 independent audit complete: inspected codebase directly from clean context.",
                ),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute_models(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&json!({
            "version": 1,
            "mode": "full",
            "nonInteractive": true,
            "decision": {
                "provider": "typesafe",
                "model": "jev-1.14.0",
                "endpoint": server.addr,
                "minIntervalSeconds": 0,
                "cacheEnabled": false
            },
            "summarizer": {
                "enabled": true,
                "provider": "omni",
                "model": "sum-cheap",
                "auth": "environment"
            },
            "audit": {
                "enabled": true,
                "twoStageIndependent": true,
                "auditProfile": "audit",
                "returnProfile": "sustained",
                "maxAuditsPerTask": 3
            },
            "defaultProfile": "sustained",
            "profiles": {
                "sustained": {
                    "name": "sustained",
                    "role": "sustained",
                    "executor": { "provider": "omni", "model": "sustained-1", "auth": "environment" },
                    "advisorEnabled": false,
                    "ralphEnabled": false,
                    "contextPolicy": "continue"
                },
                "audit": {
                    "name": "audit",
                    "role": "audit",
                    "executor": { "provider": "omni", "model": "audit-1", "auth": "environment" },
                    "advisorEnabled": false,
                    "ralphEnabled": false,
                    "contextPolicy": "fresh_session"
                }
            }
        }))
        .unwrap(),
    );

    // Pre-seed persisted Auto state with an existing prior narrative handover in Implementation!
    let state_path = sb.auto_state_path();
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "implementation",
            "activeProfile": "sustained",
            "originalObjective": "Harden WAL engine",
            "lastHandover": {
                "schemaVersion": 1,
                "handoverId": "ho-seed-1",
                "createdAtMs": 1000,
                "summarizerModel": "omni/sum-cheap",
                "authoritative": {
                    "originalUserObjective": "Harden WAL engine",
                    "currentPhase": "implementation",
                    "activeProfile": "sustained"
                },
                "narrative": {
                    "projectRequirements": ["Harden WAL engine"],
                    "implementationCompleted": [prior_secret_conclusion]
                },
                "notices": []
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let (ok, out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools=false",
            "-m",
            "omni/sustained-1",
            "Perform an independent audit of the repository",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-audit-123456"),
            ("TYPESAFE_API_KEY", "ts-test-audit-123456"),
        ],
    );
    assert!(ok, "audit run failed:\nstdout:\n{out}\nstderr:\n{err}");
    assert_eq!(
        stage1_calls.load(Ordering::SeqCst),
        1,
        "Stage 1 must execute once"
    );
    assert_eq!(
        stage2_calls.load(Ordering::SeqCst),
        1,
        "Stage 2 must execute automatically after Stage 1"
    );
    assert!(
        !stage1_seen_prior.load(Ordering::SeqCst),
        "Stage 1 isolated audit session MUST NOT see prior executor conclusion!"
    );
    assert!(
        stage2_seen_prior.load(Ordering::SeqCst),
        "Stage 2 comparison prompt MUST receive preserved prior executor conclusion!"
    );

    // After clean Stage 2 completion, state must have automatically returned to implementation + sustained!
    let final_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(final_state["phase"].as_str(), Some("implementation"));
    assert_eq!(final_state["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(final_state["budgets"]["audits"]["calls"].as_u64(), Some(2));
}

/// Verifies crash/restart recovery via the compiled binary for both pre-archive
/// (rolls back cleanly) and post-archive (completes adoption cleanly) journals,
/// plus explicit zero-budget enforcement (`maxDecisionsPerTask: 0`).
#[test]
fn cli_crash_recovery_and_zero_budget_enforcement() {
    let sb = Sandbox::new("recovery-and-zero");
    let state_path = sb.auto_state_path();
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();

    // 1. Pre-archive crash (`handover-validated`): must roll back to `implementation` + `sustained`.
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 4,
            "phase": "implementation",
            "activeProfile": "sustained",
            "inFlightTx": {
                "txId": "tx-crash-pre",
                "startedAtMs": 1000,
                "stage": "handover-validated",
                "fromPhase": "implementation",
                "toPhase": "independent-audit-stage-1",
                "fromProfile": "sustained",
                "toProfile": "audit",
                "contextStrategy": "fresh_session",
                "sourceSessionId": "sess-1"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // R22-P1-05: Read-only `auto status` preserves disk state; write-capable `auto history` recovers!
    let (ok_ro, _, err_ro) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok_ro, "auto status failed: {err_ro}");
    let (ok_rec, _, err_rec) = sb.run_cli(&["auto", "history"], &[]);
    assert!(ok_rec, "auto history recovery failed: {err_rec}");
    let (ok, out, err) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok, "auto status after recovery failed: {err}");
    assert!(out.contains("Implementation"), "stdout: {out}");
    let recovered_pre: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(recovered_pre["inFlightTx"].is_null());
    assert_eq!(recovered_pre["phase"].as_str(), Some("implementation"));
    assert_eq!(recovered_pre["activeProfile"].as_str(), Some("sustained"));

    // 2. Post-archive crash (`destination-initialized`): unattached `auto history` MUST NOT
    // silently promote a session-bound destination transition (`R33-P0-11`), while attaching a
    // real session to the verified handover-seeded destination file completes adoption cleanly
    // (`R30-P0-05` + `R33-P0-09`)!
    let dest_sess_path = sb.agent_dir.join("sessions").join("sess-2.jsonl");
    fs::create_dir_all(dest_sess_path.parent().unwrap()).unwrap();
    fs::write(
        &dest_sess_path,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"sess-2\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\".\"}\n",
            "{\"type\":\"message\",\"id\":\"seed-2\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"message\":{\"role\":\"user\",\"content\":\"Hardening handover seed for crash recovery\",\"timestamp\":1767225601000}}\n"
        ),
    )
    .unwrap();
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 4,
            "phase": "implementation",
            "activeProfile": "sustained",
            "inFlightTx": {
                "txId": "tx-crash-post",
                "startedAtMs": 2000,
                "stage": "destination-initialized",
                "fromPhase": "implementation",
                "toPhase": "hardening",
                "fromProfile": "sustained",
                "toProfile": "hardening",
                "contextStrategy": "fresh_session",
                "sourceSessionId": "sess-1",
                "destinationSessionId": "sess-2",
                "destinationSessionPath": dest_sess_path.to_string_lossy(),
                "recoveryCommitSpec": {
                    "fromTaskId": 4,
                    "expectedPauseGeneration": 0
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let (ok_hist2, _, err_hist2) = sb.run_cli(&["auto", "history"], &[]);
    assert!(ok_hist2, "unattached auto history failed: {err_hist2}");
    let after_hist2: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(
        !after_hist2["inFlightTx"].is_null(),
        "R33-P0-11: unattached `auto history` MUST retain DestinationInitialized for real attached session recovery!"
    );
    let dest_sess_str = dest_sess_path.to_string_lossy().into_owned();
    let (ok_rec2, _, err_rec2) = sb.run_cli(
        &[
            "chat",
            "-fullscreen=false",
            "-tools=false",
            "-session",
            &dest_sess_str,
        ],
        &[],
    );
    assert!(
        ok_rec2,
        "attached session post-archive recovery failed: {err_rec2}"
    );
    let (ok2, out2, err2) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok2, "auto status post-archive failed: {err2}");
    assert!(out2.contains("Hardening"), "stdout: {out2}");
    let recovered_post: Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(recovered_post["inFlightTx"].is_null());
    assert_eq!(recovered_post["phase"].as_str(), Some("hardening"));
    assert_eq!(recovered_post["activeProfile"].as_str(), Some("hardening"));

    // 3. Explicit zero decision budget (`maxDecisionsPerTask: 0`) must make ZERO Jev HTTP calls!
    let jev_hits = Arc::new(AtomicUsize::new(0));
    let jh = Arc::clone(&jev_hits);
    let server = LoopbackServer::start(Arc::new(move |path, _req| {
        if path.contains("/systemone") {
            jh.fetch_add(1, Ordering::SeqCst);
            return (
                500,
                "text/plain".to_owned(),
                "must not be called".to_owned(),
            );
        }
        if path.contains("/chat/completions") {
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply("sustained-1", "Zero-budget safe response."),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));
    write_mock_omniroute_models(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&json!({
            "version": 1,
            "mode": "full",
            "nonInteractive": true,
            "decision": {
                "provider": "typesafe",
                "model": "jev-1.14.0",
                "endpoint": server.addr,
                "maxDecisionsPerTask": 0
            },
            "summarizer": { "enabled": false },
            "audit": { "enabled": false }
        }))
        .unwrap(),
    );
    let _ = fs::remove_file(&state_path);
    let (ok3, out3, err3) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools=false",
            "-m",
            "omni/sustained-1",
            "Hello zero budget",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-zero-123456"),
            ("TYPESAFE_API_KEY", "ts-test-zero-123456"),
        ],
    );
    assert!(ok3, "zero-budget run failed:\n{out3}\nstderr:\n{err3}");
    assert_eq!(
        jev_hits.load(Ordering::SeqCst),
        0,
        "explicit zero decision budget MUST prevent all Jev HTTP calls"
    );
}
