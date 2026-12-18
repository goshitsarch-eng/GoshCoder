//! Compiled-binary integration test matrix for GoshCoder 2.3.3.
//!
//! Exercises the real compiled `goshcoder` binary end-to-end against hermetic
//! loopback HTTP providers, mock external CLI agents, and real child processes
//! covering every Section 26 acceptance scenario plus deterministic hardening
//! completion (Requests #3 & #4) and 2.3.2 session recovery.
//!
//! Strictly hermetic: isolated `GOSHCODER_AGENT_DIR`, `HOME`, scrubbed ambient
//! provider keys, loopback servers only.

#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static SEQ: AtomicU32 = AtomicU32::new(1);

struct Sandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home_dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-v233-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home_dir = root.join("home");
        fs::create_dir_all(workspace.join("kernel")).expect("create workspace");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home_dir).expect("create home dir");
        fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"goshdos-v233\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            workspace.join("kernel/nvme.c"),
            "int nvme_init(void) { return 0; }\n",
        )
        .expect("write nvme.c");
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

    fn live_snapshot_path(&self) -> PathBuf {
        let canonical =
            fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        self.agent_dir.join("auto").join(format!("live-{hex}.json"))
    }

    fn read_auto_state(&self) -> Value {
        let text = fs::read_to_string(self.auto_state_path()).expect("read persisted auto state");
        serde_json::from_str(&text).expect("parse auto state json")
    }

    fn run_cli(&self, args: &[&str], envs: &[(&str, &str)]) -> (bool, String, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
        cmd.args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home_dir)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("TMPDIR", &self.root)
            .env("BROWSER", "true")
            .env("NO_COLOR", "1")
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
        cmd.env("OMNIROUTE_API_KEY", "sk-omni-v233-test");
        cmd.env("TYPESAFE_API_KEY", "ts-jev-v233-test");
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

type Resp = (u16, String, Vec<(String, String)>, String);
type Handler = Arc<dyn Fn(&str, &Value) -> Resp + Send + Sync>;

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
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
                        let handler = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                            let mut first = String::new();
                            if reader.read_line(&mut first).is_err() || first.is_empty() {
                                return;
                            }
                            let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 && reader.read_exact(&mut body).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                            let (status, content_type, extra_headers, resp_body) =
                                handler(&path, &req);
                            let reason = match status {
                                200 => "OK",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                503 => "Service Unavailable",
                                _ => "Status",
                            };
                            let mut head = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                resp_body.len()
                            );
                            for (hk, hv) in extra_headers {
                                head.push_str(&format!("{hk}: {hv}\r\n"));
                            }
                            head.push_str("\r\n");
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(resp_body.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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

fn write_mock_omniroute(sb: &Sandbox, addr: &str) {
    sb.write_agent_file(
        "omniroute.json",
        &serde_json::to_string_pretty(&json!({
            "serverUrl": addr,
            "models": [
                {
                    "id": "opus-high",
                    "name": "Claude Opus 5.5 High",
                    "reasoning": true,
                    "contextWindow": 200000,
                    "maxTokens": 16384,
                    "toolCalling": true,
                    "cost": {"input": 5.0, "output": 25.0, "cacheRead": 0.5, "cacheWrite": 1.0}
                },
                {
                    "id": "neon-xhigh",
                    "name": "Gemini Neon XHigh",
                    "reasoning": true,
                    "contextWindow": 200000,
                    "maxTokens": 16384,
                    "toolCalling": true,
                    "cost": {"input": 2.0, "output": 8.0, "cacheRead": 0.2, "cacheWrite": 0.5}
                },
                {
                    "id": "wonder-full",
                    "name": "Muse Wonder Full Max",
                    "reasoning": true,
                    "contextWindow": 200000,
                    "maxTokens": 16384,
                    "toolCalling": true,
                    "cost": {"input": 3.0, "output": 12.0, "cacheRead": 0.3, "cacheWrite": 0.6}
                },
                {
                    "id": "ember-sustained",
                    "name": "Muse Ember 1.1 Max",
                    "reasoning": false,
                    "contextWindow": 200000,
                    "maxTokens": 16384,
                    "toolCalling": true,
                    "cost": {"input": 1.0, "output": 4.0, "cacheRead": 0.1, "cacheWrite": 0.2}
                },
                {
                    "id": "haiku-55",
                    "name": "Claude Haiku 5.5",
                    "reasoning": false,
                    "contextWindow": 200000,
                    "maxTokens": 8192,
                    "toolCalling": true,
                    "cost": {"input": 0.25, "output": 1.25, "cacheRead": 0.03, "cacheWrite": 0.05}
                }
            ]
        }))
        .unwrap(),
    );
}

fn full_auto_config(
    addr: &str,
    hardening_advisor: bool,
    _max_revision_rounds: u32,
    jev_timeout_secs: u64,
) -> Value {
    json!({
        "version": 1,
        "mode": "full",
        "nonInteractive": true,
        "defaultProfile": "sustained",
        "maxHardeningContinuationTurns": 12,
        "decision": {
            "provider": "typesafe",
            "model": "jev-1.14-20261014",
            "endpoint": addr,
            "timeoutSeconds": jev_timeout_secs,
            "maxRetries": 0,
            "confidenceThreshold": 0.70,
            "highImpactConfidenceThreshold": 0.85,
            "minIntervalSeconds": 0,
            "maxDecisionsPerTask": 24,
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
            "auditProfile": "independent-audit",
            "hardeningProfile": "hardening",
            "returnProfile": "sustained",
            "everyNRalphIterations": 15,
            "everyMinutes": 180,
            "maxAuditsPerTask": 5
        },
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": {"provider": "omni", "model": "ember-sustained", "thinking": "off"},
                "advisorEnabled": true,
                "advisor": {"provider": "omni", "model": "opus-high", "thinking": "high"},
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 8,
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "omni", "model": "neon-xhigh", "thinking": "high"},
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": true,
                "ralphMaxIterations": 100,
                "verificationRequired": true
            },
            "independent-audit": {
                "name": "independent-audit",
                "role": "audit",
                "executor": {"provider": "omni", "model": "neon-xhigh", "thinking": "high"},
                "advisorEnabled": true,
                "advisor": {"provider": "omni", "model": "opus-high", "thinking": "high"},
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 12,
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "omni", "model": "wonder-full", "thinking": "high"},
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": false,
                "verificationRequired": false
            },
            "hardening": {
                "name": "hardening",
                "role": "hardening",
                "executor": {"provider": "omni", "model": "opus-high", "thinking": "high"},
                "advisorEnabled": hardening_advisor,
                "advisor": {"provider": "omni", "model": "neon-xhigh", "thinking": "high"},
                "advisorPolicy": "strict",
                "advisorMaxPerTask": 12,
                "arbitratorEnabled": true,
                "arbitrator": {"provider": "omni", "model": "wonder-full", "thinking": "high"},
                "allowArbitratorAsSubstituteAdvisor": true,
                "ralphEnabled": false,
                "verificationRequired": true
            }
        }
    })
}

fn write_advisor_config(sb: &Sandbox, max_revision_rounds: u32, timeout_secs: u32) {
    sb.write_agent_file(
        "advisor.json",
        &serde_json::to_string_pretty(&json!({
            "enabled": false,
            "policy": "strict",
            "maxRevisionRounds": max_revision_rounds,
            "maxPerTask": 12,
            "maxPerSession": 40,
            "independence": "significant",
            "timeoutSeconds": timeout_secs,
            "retries": 0
        }))
        .unwrap(),
    );
}

fn sse_text_with_usage(model: &str, text: &str, usage: Option<Value>) -> String {
    let mut out = String::new();
    let c1 = json!({
        "id": "chatcmpl-v233",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    out.push_str(&format!("data: {c1}\n\n"));
    let mut c2 = json!({
        "id": "chatcmpl-v233",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    if let Some(u) = usage {
        c2["usage"] = u;
    }
    out.push_str(&format!("data: {c2}\n\n"));
    out.push_str("data: [DONE]\n\n");
    out
}

fn sse_tool_calls_with_usage(
    model: &str,
    calls: &[(&str, &str, Value)],
    usage: Option<Value>,
) -> String {
    let mut out = String::new();
    for (idx, (id, name, args)) in calls.iter().enumerate() {
        let c = json!({
            "id": "chatcmpl-v233-tc",
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string()
                        }
                    }]
                },
                "finish_reason": Value::Null
            }]
        });
        out.push_str(&format!("data: {c}\n\n"));
    }
    let mut end = json!({
        "id": "chatcmpl-v233-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    });
    if let Some(u) = usage {
        end["usage"] = u;
    }
    out.push_str(&format!("data: {end}\n\n"));
    out.push_str("data: [DONE]\n\n");
    out
}

fn summarizer_json() -> String {
    json!({
        "projectRequirements": ["Complete verified hardening and resume sustained mission"],
        "architecturalDecisions": ["Preserve sustained return profile and exact Ralph iteration count"],
        "implementationCompleted": ["Resolved blocking findings and verified test suites"],
        "filesAndComponents": ["kernel/nvme.c"],
        "confirmedDefects": [],
        "pendingWork": ["Continue sustained Ralph iteration"],
        "failedApproaches": [],
        "testResults": ["Fresh verification checks passed"],
        "verificationLimitations": ["Loopback test fixture"],
        "evidenceLocations": ["kernel/nvme.c"],
        "recommendedNextAction": "Resume sustained implementation phase",
        "uncertainties": []
    })
    .to_string()
}

fn jev_generic_reply(req: &Value, situation: &str, confidence: f64) -> String {
    let mut answers = serde_json::Map::new();
    if let Some(qs) = req["questions"].as_object() {
        for (qid, q) in qs {
            if qid == "situation" {
                answers.insert(
                    qid.clone(),
                    json!({
                        "type": "choice",
                        "choice": situation,
                        "probabilities": { situation: confidence },
                        "confidence": confidence
                    }),
                );
            } else if qid == "is_continuation" {
                answers.insert(
                    qid.clone(),
                    json!({ "type": "noul", "noul": 0.95, "confidence": 0.92 }),
                );
            } else if qid == "context_strategy" {
                answers.insert(
                    qid.clone(),
                    json!({
                        "type": "choice",
                        "choice": "continue",
                        "probabilities": { "continue": 0.95 },
                        "confidence": 0.95
                    }),
                );
            } else if q["type"] == "score" {
                answers.insert(
                    qid.clone(),
                    json!({ "type": "score", "score": 3.0, "probabilities": {"3": 0.92}, "confidence": 0.92 }),
                );
            } else if q["type"] == "choice" {
                let first = q["criteria"]
                    .as_object()
                    .and_then(|c| c.keys().next().cloned())
                    .unwrap_or_else(|| "continue".to_owned());
                answers.insert(
                    qid.clone(),
                    json!({ "type": "choice", "choice": first, "probabilities": { first: 0.92 }, "confidence": 0.92 }),
                );
            } else {
                answers.insert(
                    qid.clone(),
                    json!({ "type": "noul", "noul": 0.15, "confidence": 0.85 }),
                );
            }
        }
    }
    json!({
        "model": "jev-1.14-20261014",
        "answers": answers,
        "usage": {"input_tokens": 900, "output_tokens": 0, "cost": 0.0002}
    })
    .to_string()
}

fn seed_hardening_state(
    sb: &Sandbox,
    blocking_open: usize,
    non_blocking_open: usize,
    return_profile: Option<&str>,
    suspended_ralph: Option<&str>,
) {
    let mut confirmed = Vec::new();
    let mut flat = Vec::new();
    for i in 1..=blocking_open {
        let fid = format!("F-{i:02}");
        confirmed.push(json!({
            "findingId": fid,
            "severity": "critical",
            "summary": format!("Blocking defect {i}"),
            "affectedComponents": ["kernel/nvme.c"],
            "evidence": "kernel/nvme.c:1",
            "confirmed": true,
            "blocking": true,
            "resolved": false
        }));
        flat.push(json!({
            "id": i,
            "findingId": format!("F-{i:02}"),
            "severity": "critical",
            "summary": format!("Blocking defect {i}"),
            "evidence": "kernel/nvme.c:1",
            "blocking": true,
            "resolved": false
        }));
    }
    for j in 1..=non_blocking_open {
        let id = blocking_open + j;
        let fid = format!("F-{id:02}");
        confirmed.push(json!({
            "findingId": fid,
            "severity": "medium",
            "summary": format!("Non-blocking note {j}"),
            "affectedComponents": ["kernel/nvme.c"],
            "evidence": "kernel/nvme.c:2",
            "confirmed": true,
            "blocking": false,
            "resolved": false
        }));
        flat.push(json!({
            "id": id,
            "findingId": format!("F-{id:02}"),
            "severity": "medium",
            "summary": format!("Non-blocking note {j}"),
            "evidence": "kernel/nvme.c:2",
            "blocking": false,
            "resolved": false
        }));
    }
    let state_path = sb.auto_state_path();
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "hardening",
            "activeProfile": "hardening",
            "returnProfile": return_profile,
            "originalObjective": "Complete GoshDOS hardening and resume sustained mission",
            "suspendedRalphLoop": suspended_ralph,
            "ralphMissionAuthorized": suspended_ralph.is_some(),
            "auditFindings": flat,
            "activeAudit": {
                "auditId": "audit-recovered-1-1",
                "stage": 2,
                "sourceRevision": "5e17081",
                "scopeReviewed": ["kernel/nvme.c"],
                "confirmedFindings": confirmed,
                "requiresHardening": true,
                "status": "completed-with-confirmed-findings",
                "submittedVia": "tool",
                "advisorReviewCompleted": true
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

fn seed_suspended_ralph_loop(sb: &Sandbox, loop_name: &str, iteration: u64) {
    let ralph_dir = sb.workspace.join(".ralph");
    fs::create_dir_all(&ralph_dir).unwrap();
    let task_file = format!(".ralph/{loop_name}.md");
    fs::write(
        sb.workspace.join(&task_file),
        "# GoshDOS Mission\nContinue driver implementation after hardening.\n",
    )
    .unwrap();
    fs::write(
        ralph_dir.join(format!("{loop_name}.state.json")),
        serde_json::to_string_pretty(&json!({
            "name": loop_name,
            "taskFile": task_file,
            "iteration": iteration,
            "maxIterations": 100,
            "itemsPerIteration": 1,
            "reflectEvery": 5,
            "reflectInstructions": "",
            "active": false,
            "status": "paused",
            "startedAt": "2026-12-12T00:00:00Z",
            "lastReflectionAt": 10
        }))
        .unwrap(),
    )
    .unwrap();
}

// ===========================================================================
// 1. Deterministic Hardening Completion across ALL 4 Jev Failure Modes
//    (Requests #3 & #4: 52%/85% low confidence, malformed JSON, timeout, 503)
// ===========================================================================
#[test]
fn v233_hardening_deterministic_completion_across_all_4_jev_failure_modes() {
    #[derive(Clone, Copy)]
    enum JevMode {
        LowConfidence52,
        MalformedJson,
        Timeout,
        Unavailable503,
    }

    for (label, mode) in [
        ("jev-low-conf-52", JevMode::LowConfidence52),
        ("jev-malformed", JevMode::MalformedJson),
        ("jev-timeout", JevMode::Timeout),
        ("jev-unavailable-503", JevMode::Unavailable503),
    ] {
        let sb = Sandbox::new(label);
        let step = Arc::new(AtomicUsize::new(0));
        let step_h = Arc::clone(&step);

        let server = MockServer::start(Arc::new(move |path, req| {
            if path.contains("/v1/systemone") {
                let is_checkpoint = req["questions"].get("situation").is_some();
                if !is_checkpoint {
                    return (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_generic_reply(req, "productive_work", 0.92),
                    );
                }
                return match mode {
                    JevMode::LowConfidence52 => (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        jev_generic_reply(req, "hardening_verified", 0.52),
                    ),
                    JevMode::MalformedJson => (
                        200,
                        "application/json".to_owned(),
                        vec![],
                        "{not-valid-json-from-jev".to_owned(),
                    ),
                    JevMode::Timeout => {
                        thread::sleep(Duration::from_millis(2_400));
                        (
                            200,
                            "application/json".to_owned(),
                            vec![],
                            jev_generic_reply(req, "hardening_verified", 0.90),
                        )
                    }
                    JevMode::Unavailable503 => (
                        503,
                        "application/json".to_owned(),
                        vec![],
                        r#"{"error":{"message":"Jev service temporarily unavailable"}}"#.to_owned(),
                    ),
                };
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-55" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &summarizer_json(), None),
                    );
                }
                if model == "neon-xhigh" {
                    let all = req["messages"].to_string();
                    if !all.contains("Step 2 of 2") && all.contains("deliberately not been shown") {
                        return (
                            200,
                            "text/event-stream".to_owned(),
                            vec![],
                            sse_text_with_usage(
                                model,
                                "Step 1 independent check: F-01 fixed cleanly and fresh checks passed.",
                                None,
                            ),
                        );
                    }
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "1. Assessment\nAll blocking findings resolved and verified.\n\n\
                             2. Risks and blind spots\n2 non-blocking items remain tracked.\n\n\
                             3. Concrete recommendations\nReturn to sustained development.\n\n\
                             4. Verification\nFresh python3 verification passed.\n\n\
                             5. Confidence\nhigh\n\n\
                             6. Recommendation status\nproceed\n",
                            None,
                        ),
                    );
                }
                if model == "ember-sustained" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Resumed sustained Ralph mission iteration.",
                            None,
                        ),
                    );
                }
                let n = step_h.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_tool_calls_with_usage(
                            model,
                            &[
                                (
                                    "tc-bash",
                                    "bash",
                                    json!({"command": "python3 -c \"assert 2 + 2 == 4; print('67/67 passed')\""}),
                                ),
                                (
                                    "tc-resolve",
                                    "resolve_audit_findings",
                                    json!({
                                        "resolvedFindingIds": ["F-01"],
                                        "resolutionEvidence": "Fixed NVMe alignment; fresh python3 check passed 67/67"
                                    }),
                                ),
                            ],
                            None,
                        ),
                    );
                }
                if n == 1 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_tool_calls_with_usage(
                            model,
                            &[(
                                "tc-adv",
                                "consult_advisor",
                                json!({
                                    "category": "final_verification",
                                    "reason": "Hardening verification complete",
                                    "objective": "Approve verified F-01 hardening resolution",
                                    "proposed_approach": "F-01 resolved and fresh verification passed"
                                }),
                            )],
                            None,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "Hardening complete: F-01 resolved, verified, and advisor approved.",
                        None,
                    ),
                );
            }
            (404, "text/plain".to_owned(), vec![], "not found".to_owned())
        }));

        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&full_auto_config(
                &server.addr,
                true,
                3,
                if matches!(mode, JevMode::Timeout) {
                    1
                } else {
                    15
                },
            ))
            .unwrap(),
        );
        write_advisor_config(&sb, 3, 30);
        seed_hardening_state(&sb, 1, 2, Some("sustained"), Some("goshdos-os"));
        seed_suspended_ralph_loop(&sb, "goshdos-os", 14);

        let (ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools",
                "-m",
                "omni/opus-high",
                "Verify F-01, submit resolution, obtain advisor proceed, and complete hardening",
            ],
            &[],
        );
        assert!(
            ok,
            "{label}: deterministic hardening completion failed:\n{err}"
        );

        let st = sb.read_auto_state();
        assert_eq!(
            st["phase"].as_str(),
            Some("implementation"),
            "{label}: must deterministically return to Implementation"
        );
        assert_eq!(
            st["activeProfile"].as_str(),
            Some("sustained"),
            "{label}: must activate sustained return profile"
        );
        assert_eq!(
            st["paused"].as_bool(),
            Some(false),
            "{label}: must not be paused"
        );
        let hist = st["history"].as_array().expect("history");
        let hc = hist
            .iter()
            .find(|e| e["trigger"] == "hardening-complete")
            .expect("hardening-complete history entry");
        assert_eq!(
            hc["decisionAuthority"].as_str(),
            Some("deterministic-policy")
        );
        assert_eq!(hc["policyOutcome"].as_str(), Some("deterministic-policy"));
        // Verify original Ralph loop resumed at preserved iteration without duplication!
        let ralph_raw =
            fs::read_to_string(sb.workspace.join(".ralph/goshdos-os.state.json")).unwrap();
        let ralph_st: Value = serde_json::from_str(&ralph_raw).unwrap();
        assert!(
            ralph_st["iteration"].as_u64().unwrap_or(0) >= 14,
            "{label}: preserved Ralph iteration count must not reset"
        );
    }
}

// ===========================================================================
// 2. Hardening Negative Controls (NEVER bypass mandatory criteria!)
// ===========================================================================
#[test]
fn v233_hardening_negative_controls_retain_or_pause_with_exact_missing_requirement() {
    // Case A: All blocking findings resolved + fresh check, BUT hardening advisor enabled
    // and NO advisor `proceed` yet -> MUST NOT transition to Implementation!
    let sb = Sandbox::new("neg-missing-advisor");
    let step = Arc::new(AtomicUsize::new(0));
    let step_h = Arc::clone(&step);
    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "hardening_verified", 0.99),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let n = step_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[
                            (
                                "tc-b",
                                "bash",
                                json!({"command": "python3 -c \"print('PASS')\""}),
                            ),
                            (
                                "tc-r",
                                "resolve_audit_findings",
                                json!({
                                    "resolvedFindingIds": ["F-01"],
                                    "resolutionEvidence": "Verified pass"
                                }),
                            ),
                        ],
                        None,
                    ),
                );
            }
            // Subsequent continuation turns refuse to call consult_advisor -> must pause naming advisor!
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Done without consulting advisor.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));
    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, true, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 30);
    seed_hardening_state(&sb, 1, 0, Some("sustained"), None);

    let (ok, _o, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/opus-high",
            "Resolve F-01 without advisor review",
        ],
        &[],
    );
    assert!(
        !ok,
        "missing advisor proceed must prevent completion: {err}"
    );
    let st = sb.read_auto_state();
    assert_ne!(st["phase"].as_str(), Some("implementation"));
    assert_eq!(st["paused"].as_bool(), Some(true));
    let reason = st["pauseReason"].as_str().unwrap_or("");
    assert!(
        reason.to_ascii_lowercase().contains("advisor"),
        "pause reason must name missing advisor review: {reason}"
    );

    // Case B: Unconfigured / unauthorized return profile -> MUST pause naming return profile!
    let sb2 = Sandbox::new("neg-missing-return-profile");
    let step2 = Arc::new(AtomicUsize::new(0));
    let step2_h = Arc::clone(&step2);
    let server2 = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "hardening_verified", 0.99),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let n = step2_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[
                            (
                                "tc-b2",
                                "bash",
                                json!({"command": "python3 -c \"print('PASS')\""}),
                            ),
                            (
                                "tc-r2",
                                "resolve_audit_findings",
                                json!({
                                    "resolvedFindingIds": ["F-01"],
                                    "resolutionEvidence": "Verified pass"
                                }),
                            ),
                        ],
                        None,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "All done.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));
    write_mock_omniroute(&sb2, &server2.addr);
    let mut cfg2 = full_auto_config(&server2.addr, false, 3, 15);
    cfg2["audit"]["returnProfile"] = json!("nonexistent-profile");
    cfg2["defaultProfile"] = json!("nonexistent-profile");
    sb2.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg2).unwrap());
    write_advisor_config(&sb2, 3, 30);
    seed_hardening_state(&sb2, 1, 0, Some("nonexistent-profile"), None);

    let (ok2, _o2, err2) = sb2.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/opus-high",
            "Complete hardening with invalid return profile",
        ],
        &[],
    );
    assert!(
        !ok2,
        "invalid return profile must pause explicitly rather than silently completing: {err2}"
    );
    let st2 = sb2.read_auto_state();
    assert_eq!(st2["paused"].as_bool(), Some(true));
    let reason2 = st2["pauseReason"].as_str().unwrap_or("");
    assert!(
        reason2.contains("nonexistent-profile") && reason2.contains("not defined"),
        "pause reason must identify missing return profile: {reason2}"
    );
}

// ===========================================================================
// 3. Exact 2.3.2 GoshDOS `paused-low-confidence` Session Recovery (Request #4)
// ===========================================================================
#[test]
fn v233_recover_232_paused_low_confidence_goshdos_session_without_repeating_hardening() {
    let sb = Sandbox::new("recover-232-goshdos");
    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "OK", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, true, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 30);
    seed_suspended_ralph_loop(&sb, "goshdos-os", 14);

    // Seed the EXACT persisted 2.3.2 GoshDOS state described in Request #4:
    // - Lifecycle: Paused, Active profile: hardening
    // - 9 confirmed findings, 2 open (non-blocking), 0 open blocking
    // - advisor_reviewed=true, structured hardening resolution submitted
    // - Last decision #8: paused -> hardening, 52% vs 85%, deterministic-fallback, paused-low-confidence
    let mut confirmed = Vec::new();
    let mut flat = Vec::new();
    for i in 1..=7 {
        confirmed.push(json!({
            "findingId": format!("F-{i:02}"),
            "severity": "critical",
            "summary": format!("Blocking kernel defect {i}"),
            "affectedComponents": ["kernel/nvme.c"],
            "evidence": "kernel/nvme.c:10",
            "confirmed": true,
            "blocking": true,
            "resolved": true,
            "resolutionEvidence": "Fixed in commit 5e17081; 67/67 unit + NVMe/VirtIO/USB 4Kn/ACPI tests passed"
        }));
        flat.push(json!({
            "id": i,
            "findingId": format!("F-{i:02}"),
            "severity": "critical",
            "summary": format!("Blocking kernel defect {i}"),
            "evidence": "Fixed in commit 5e17081; all verification suites passed",
            "blocking": true,
            "resolved": true
        }));
    }
    for i in 8..=9 {
        confirmed.push(json!({
            "findingId": format!("F-{i:02}"),
            "severity": "medium",
            "summary": format!("Non-blocking follow-up {i}"),
            "affectedComponents": ["kernel/usb.c"],
            "evidence": "kernel/usb.c:42",
            "confirmed": true,
            "blocking": false,
            "resolved": false
        }));
        flat.push(json!({
            "id": i,
            "findingId": format!("F-{i:02}"),
            "severity": "medium",
            "summary": format!("Non-blocking follow-up {i}"),
            "evidence": "kernel/usb.c:42",
            "blocking": false,
            "resolved": false
        }));
    }

    let st_path = sb.auto_state_path();
    fs::create_dir_all(st_path.parent().unwrap()).unwrap();
    fs::write(
        &st_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "paused",
            "paused": true,
            "pauseReason": "Jev confidence 52% below 85% high-impact threshold",
            "activeProfile": "hardening",
            "returnProfile": "sustained",
            "originalObjective": "Build and harden GoshDOS OS",
            "suspendedRalphLoop": "goshdos-os",
            "ralphMissionAuthorized": true,
            "auditsInTask": 1,
            "hardeningCyclesInTask": 1,
            "auditFindings": flat,
            "activeAudit": {
                "auditId": "audit-recovered-1-1",
                "stage": 2,
                "sourceRevision": "5e17081",
                "scopeReviewed": ["kernel/nvme.c", "kernel/usb.c"],
                "confirmedFindings": confirmed,
                "requiresHardening": true,
                "status": "completed-with-confirmed-findings",
                "submittedVia": "tool",
                "advisorReviewCompleted": true
            },
            "history": [{
                "id": 8,
                "timestampMs": 1797100000000i64,
                "trigger": "hardening-complete",
                "category": "feature_freeze_hardening",
                "complexity": 5,
                "risk": "high",
                "selectedProfile": "sustained",
                "confidence": 0.52,
                "confidenceKind": "checkpoint-situation",
                "appliedThreshold": 0.85,
                "decisionAuthority": "deterministic-fallback",
                "jevRecommendationStatus": "rejected-low-confidence",
                "policyOutcome": "paused-low-confidence",
                "fromPhase": "paused",
                "toPhase": "hardening",
                "fromProfile": "hardening",
                "toProfile": "hardening",
                "contextStrategy": "continue",
                "succeeded": false
            }],
            "nextHistoryId": 9,
            "nextFindingId": 10
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. External `goshcoder auto status` surfaces recovery notice truthfully.
    let (ok_st, out_st, err_st) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok_st, "auto status failed: {err_st}");
    assert!(
        out_st.contains("Recovery available:"),
        "status must advertise 2.3.2 paused-low-confidence recovery:\n{out_st}"
    );
    assert!(
        out_st.contains("PERSISTED workspace state"),
        "external status without live session must label persisted state truthfully:\n{out_st}"
    );

    // 2. `goshcoder auto resume` deterministically recovers into `sustained` (`Implementation`)
    //    WITHOUT repeating completed hardening or losing findings / Ralph iteration 14!
    let (ok_res, out_res, err_res) = sb.run_cli(&["auto", "resume"], &[]);
    assert!(
        ok_res,
        "auto resume failed:\nstdout={out_res}\nstderr={err_res}"
    );
    assert!(
        out_res.contains("Recovered verified 2.3.2 hardening session deterministically"),
        "resume must explain deterministic recovery:\n{out_res}"
    );

    let st_after = sb.read_auto_state();
    assert_eq!(st_after["phase"].as_str(), Some("implementation"));
    assert_eq!(st_after["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(st_after["paused"].as_bool(), Some(false));
    assert_eq!(
        st_after["auditFindings"].as_array().map(Vec::len),
        Some(9),
        "all 9 audit findings must be preserved"
    );
    let ralph_raw = fs::read_to_string(sb.workspace.join(".ralph/goshdos-os.state.json")).unwrap();
    let ralph_st: Value = serde_json::from_str(&ralph_raw).unwrap();
    assert_eq!(ralph_st["status"].as_str(), Some("active"));
    assert_eq!(
        ralph_st["iteration"].as_u64(),
        Some(14),
        "exact Ralph iteration count (14) must be preserved"
    );
}

// ===========================================================================
// 4. Incomplete Hardening + 57%/70% Low-Confidence Retention Continues Autonomously
//    (Defect #1: never silently drops to Ready while Ralph is suspended!)
// ===========================================================================
#[test]
fn v233_incomplete_hardening_low_confidence_57pct_continues_autonomously_and_resolves() {
    let sb = Sandbox::new("hardening-autonomous-continue");
    let opus_calls = Arc::new(AtomicUsize::new(0));
    let opus_calls_h = Arc::clone(&opus_calls);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            // Return 57%/70% low-confidence retention on every checkpoint (exact live Defect #1!)
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "productive_work", 0.57),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            if model == "ember-sustained" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, "Sustained mission resumed cleanly.", None),
                );
            }
            let n = opus_calls_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Turn 1: Run partial check (NVMe passed), do NOT resolve F-01 yet.
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[("tc-1", "bash", json!({"command": "echo 'NVMe 9/9 passed'"}))],
                        None,
                    ),
                );
            }
            if n == 1 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "NVMe 9/9 passed; remaining hardening checks next.",
                        None,
                    ),
                );
            }
            if n == 2 {
                // Autonomous continuation Turn 2: Run full verification + resolve F-01!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[
                            (
                                "tc-2",
                                "bash",
                                json!({"command": "python3 -c \"assert 1 == 1; print('ALL_PASS')\""}),
                            ),
                            (
                                "tc-3",
                                "resolve_audit_findings",
                                json!({
                                    "resolvedFindingIds": ["F-01"],
                                    "resolutionEvidence": "Resolved F-01 and ran full verification"
                                }),
                            ),
                        ],
                        None,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Hardening fully verified and resolved.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, false, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 30);
    seed_hardening_state(&sb, 1, 0, Some("sustained"), Some("goshdos-os"));
    seed_suspended_ralph_loop(&sb, "goshdos-os", 7);

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/opus-high",
            "Continue hardening verification",
        ],
        &[],
    );
    assert!(ok, "autonomous hardening continuation failed:\n{err}");
    assert!(
        opus_calls.load(Ordering::SeqCst) >= 3,
        "must autonomously continue past Turn 1 despite 57%/70% retention"
    );
    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("implementation"));
    assert_eq!(st["activeProfile"].as_str(), Some("sustained"));
}

// ===========================================================================
// 5. Background Verification Jobs: Completion After Turn Ends & Failure Handling
// ===========================================================================
#[cfg(unix)]
#[test]
fn v233_background_job_completes_after_turn_ends_and_wakes_continuation() {
    let sb = Sandbox::new("bg-completion-wakeup");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = Arc::clone(&calls);
    let saw_bg_update = Arc::new(AtomicBool::new(false));
    let saw_bg_h = Arc::clone(&saw_bg_update);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "productive_work", 0.60),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            let msgs_str = req["messages"].to_string();
            if msgs_str.contains("GoshCoder Background Verification Update") {
                saw_bg_h.store(true, Ordering::SeqCst);
            }
            let n = calls_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Spawn a genuine detached background job that completes AFTER this turn ends!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[(
                            "tc-bg",
                            "bash",
                            json!({"command": "nohup sh -c 'sleep 1; echo QEMU_USB_4KN_PASS > bg-qemu.log' >/dev/null 2>&1 & echo BG_STARTED"}),
                        )],
                        None,
                    ),
                );
            }
            if n == 1 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "QEMU USB 4Kn background test launched; waiting for completion.",
                        None,
                    ),
                );
            }
            if n == 2 {
                // After wakeup, read bg-qemu.log via python verification and resolve F-01!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[
                            (
                                "tc-verify",
                                "bash",
                                json!({"command": "python3 -c \"assert 'QEMU_USB_4KN_PASS' in open('bg-qemu.log').read(); print('BG_VERIFIED')\""}),
                            ),
                            (
                                "tc-res",
                                "resolve_audit_findings",
                                json!({
                                    "resolvedFindingIds": ["F-01"],
                                    "resolutionEvidence": "Background QEMU USB 4Kn log confirmed QEMU_USB_4KN_PASS"
                                }),
                            ),
                        ],
                        None,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Background test verified and F-01 resolved.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, false, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 30);
    seed_hardening_state(&sb, 1, 0, Some("sustained"), None);

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/opus-high",
            "Launch background QEMU test and follow through to completion",
        ],
        &[],
    );
    assert!(ok, "background job wakeup run failed:\n{err}");
    assert!(
        sb.workspace.join("bg-qemu.log").is_file(),
        "background job must have completed before goshcoder exited"
    );
    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("implementation"));
    assert!(
        !st["backgroundJobs"].as_array().is_none_or(Vec::is_empty),
        "authoritative backgroundJobs record must be persisted:\n{st}"
    );
}

// ===========================================================================
// 6. Mandatory Advisor Long Feedback Delivery + Bounded Revision Limits
//    (Defects #3 & #4: FULL actionable feedback reaches executor; bounds enforced)
// ===========================================================================
#[test]
fn v233_mandatory_advisor_long_feedback_reaches_executor_and_bounds_enforced() {
    let sb = Sandbox::new("advisor-long-feedback-bounds");
    let executor_saw_tail_marker = Arc::new(AtomicBool::new(false));
    let saw_tail_h = Arc::clone(&executor_saw_tail_marker);
    let advisor_calls = Arc::new(AtomicUsize::new(0));
    let adv_calls_h = Arc::clone(&advisor_calls);
    let auditor_stage2_calls = Arc::new(AtomicUsize::new(0));
    let s2_h = Arc::clone(&auditor_stage2_calls);

    let padding =
        "Detailed audit review context sentence covering kernel DMA ring invariants. ".repeat(35);
    let tail_marker = "CRITICAL_TAIL_OBJECTION_DMA_PRP2_ALIGNMENT_MUST_CITE_LINE_214";

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "audit_needed", 0.95),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs_str = req["messages"].to_string();
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            if model == "opus-high"
                && (msgs_str.contains("deliberately not been shown")
                    || msgs_str.contains("Step 2 of 2")
                    || msgs_str.contains("Recommendation status"))
            {
                // Advisor model reviewing audit submission
                if !msgs_str.contains("Step 2 of 2")
                    && msgs_str.contains("deliberately not been shown")
                {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Step 1 independent view: evidence supports hardening required.",
                            None,
                        ),
                    );
                }
                let ac = adv_calls_h.fetch_add(1, Ordering::SeqCst);
                if ac == 0 {
                    // Consultation #1: Very long response (>2,500 chars) with critical actionable objection at the END!
                    let long_advice = format!(
                        "1. Assessment\nIn Step 1 I expected the evidence to support \"hardening required\" rather than \"clean\".\n\n\
                         2. Risks and blind spots\n{padding}\n\
                         - {tail_marker}\n\n\
                         3. Concrete recommendations\n- Cite kernel/nvme.c:214 and mark F-01 blocking.\n\n\
                         4. Verification\n- Record required NVMe 4Kn alignment verification command.\n\n\
                         5. Confidence\nhigh\n\n\
                         6. Recommendation status\nrevise\n"
                    );
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, &long_advice, None),
                    );
                }
                // Consultation #2: After executor receives full feedback and revises -> proceed!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Assessment\nRevised submission properly cites kernel/nvme.c:214.\n\n\
                         2. Risks and blind spots\nNone remaining.\n\n\
                         3. Concrete recommendations\nProceed to hardening.\n\n\
                         4. Verification\nNVMe 4Kn suite specified.\n\n\
                         5. Confidence\nhigh\n\n\
                         6. Recommendation status\nproceed\n",
                        None,
                    ),
                );
            }
            if model == "neon-xhigh" {
                if msgs_str.contains(tail_marker) {
                    saw_tail_h.store(true, Ordering::SeqCst);
                }
                let n = s2_h.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_tool_calls_with_usage(
                            model,
                            &[(
                                "tc-audit-1",
                                "submit_audit_result",
                                json!({
                                    "scopeReviewed": ["kernel/nvme.c"],
                                    "completionStatus": "completed-clean",
                                    "requiresHardening": false,
                                    "confirmedFindings": [],
                                    "suspectedFindings": [],
                                    "roadmapRecommendations": []
                                }),
                            )],
                            None,
                        ),
                    );
                }
                if n == 1 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Submitted initial audit result.", None),
                    );
                }
                if n == 2 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_tool_calls_with_usage(
                            model,
                            &[(
                                "tc-audit-2",
                                "submit_audit_result",
                                json!({
                                    "scopeReviewed": ["kernel/nvme.c"],
                                    "completionStatus": "completed-with-confirmed-findings",
                                    "requiresHardening": true,
                                    "confirmedFindings": [{
                                        "findingId": "F-01",
                                        "severity": "critical",
                                        "summary": "DMA PRP2 alignment violation at kernel/nvme.c:214",
                                        "affectedComponents": ["kernel/nvme.c"],
                                        "evidence": "kernel/nvme.c:214",
                                        "requiredCorrectiveWork": "Align PRP2 entries",
                                        "verificationRequirements": ["NVMe 4Kn test suite"],
                                        "blocking": true
                                    }],
                                    "suspectedFindings": [],
                                    "roadmapRecommendations": []
                                }),
                            )],
                            None,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "Submitted revised audit citing kernel/nvme.c:214.",
                        None,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Hardening acknowledgement.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, false, 2, 15)).unwrap(),
    );
    write_advisor_config(&sb, 2, 30);

    // Seed workspace in Independent Audit Stage 2 so review_audit_phase executes directly.
    let st_path = sb.auto_state_path();
    fs::create_dir_all(st_path.parent().unwrap()).unwrap();
    fs::write(
        &st_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "independent-audit-stage-2",
            "activeProfile": "independent-audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit GoshDOS NVMe driver"
        }))
        .unwrap(),
    )
    .unwrap();

    let (_ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/neon-xhigh",
            "Submit structured Stage 2 audit result",
        ],
        &[],
    );
    assert!(
        executor_saw_tail_marker.load(Ordering::SeqCst),
        "EXECUTOR MUST RECEIVE COMPLETE ACTIONABLE ADVISOR FEEDBACK INCLUDING TAIL OBJECTION!\nstderr:\n{err}"
    );
    assert_eq!(
        advisor_calls.load(Ordering::SeqCst),
        2,
        "must complete after 2 advisor consultations (revise -> revised submission -> proceed)"
    );
}

// ===========================================================================
// 7. Rate Limit (429 + Retry-After), Slow/Silent Provider, Missing Usage &
//    Unsupported Reasoning Level
// ===========================================================================
#[test]
fn v233_rate_limit_429_slow_silent_missing_usage_and_unsupported_reasoning() {
    let sb = Sandbox::new("rate-limit-slow-usage-reasoning");
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_h = Arc::clone(&attempts);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let n = attempts_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    429,
                    "application/json".to_owned(),
                    vec![("Retry-After".to_owned(), "1".to_owned())],
                    r#"{"error":{"message":"rate limit exceeded; retry after 1s"}}"#.to_owned(),
                );
            }
            // Simulate a slow silent wait before emitting response WITHOUT usage metadata!
            thread::sleep(Duration::from_millis(250));
            return (
                200,
                "text/event-stream".to_owned(),
                vec![
                    ("x-ratelimit-remaining-requests".to_owned(), "42".to_owned()),
                    ("x-ratelimit-limit-requests".to_owned(), "100".to_owned()),
                    ("x-ratelimit-reset-requests".to_owned(), "120s".to_owned()),
                ],
                sse_text_with_usage(
                    model,
                    "Recovered from HTTP 429 rate limit cleanly despite omitted usage metadata.",
                    None,
                ),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    // Request unsupported thinking level `xhigh` on non-reasoning `ember-sustained`:
    let started = Instant::now();
    let (ok, out, err) = sb.run_cli(
        &[
            "run",
            "-m",
            "omni/ember-sustained",
            "-thinking",
            "xhigh",
            "Say hello after handling 429",
        ],
        &[],
    );
    assert!(
        ok,
        "429 retry + missing usage + unsupported thinking failed:\n{err}"
    );
    assert!(
        out.contains("Recovered from HTTP 429"),
        "expected retried reply:\n{out}"
    );
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "must retry after HTTP 429"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "must honor Retry-After backoff"
    );
}

// ===========================================================================
// 8. Zero-Confidence Continuation Fix (Defect #5) + Multi-Tool & Advisor
//    Cost Accounting + External Live vs Persisted CLI Status (Defects #6 & #10)
// ===========================================================================
#[test]
fn v233_continuation_confidence_accounting_scopes_and_live_external_status() {
    let sb = Sandbox::new("confidence-accounting-live-status");
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_h = Arc::clone(&turn);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "productive_work", 0.90),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let n = turn_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Multi-tool round 1 with explicit provider-reported cost ($0.45)!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[("tc-m1", "bash", json!({"command": "echo step1"}))],
                        Some(json!({
                            "prompt_tokens": 100000,
                            "completion_tokens": 2000,
                            "total_tokens": 102000,
                            "cost": 0.45
                        })),
                    ),
                );
            }
            // Multi-tool round 2 with explicit provider-reported cost ($0.55)!
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(
                    model,
                    "Multi-tool turn complete.",
                    Some(json!({
                        "prompt_tokens": 120000,
                        "completion_tokens": 3000,
                        "total_tokens": 123000,
                        "cost": 0.55
                    })),
                ),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    // Global default mode is Manual, while live run uses `-auto=full`!
    let mut cfg = full_auto_config(&server.addr, false, 3, 15);
    cfg["mode"] = json!("manual");
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());
    write_advisor_config(&sb, 3, 30);

    // Seed active session in Implementation so follow-up hits is_continuation fast path!
    let st_path = sb.auto_state_path();
    fs::create_dir_all(st_path.parent().unwrap()).unwrap();
    fs::write(
        &st_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "implementation",
            "activeProfile": "sustained",
            "originalObjective": "Develop GoshDOS kernel drivers"
        }))
        .unwrap(),
    )
    .unwrap();

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/neon-xhigh",
            "Continue kernel work",
        ],
        &[],
    );
    assert!(ok, "continuation accounting run failed:\n{err}");

    let st = sb.read_auto_state();
    // 1. Defect #5 fix: continuation decision MUST NOT record 0% authority=jev-validated accepted!
    let hist = st["history"].as_array().expect("history");
    assert!(!hist.is_empty());
    let first = &hist[0];
    assert_ne!(
        (
            first["confidence"].as_f64(),
            first["decisionAuthority"].as_str(),
            first["policyOutcome"].as_str()
        ),
        (Some(0.0), Some("jev-validated"), Some("accepted")),
        "MUST NEVER fabricate 0% jev-validated accepted on continuation: {first}"
    );

    // 2. Defect #10 fix: BOTH multi-tool rounds (100k+120k=220k in, 2k+3k=5k out,
    //    $0.24 at catalog $1/M in + $4/M out) must be summed (2.3.2 dropped to $0.00 / 0)!
    let exec_cost = st["budgets"]["executor"]["meteredCostUsd"]
        .as_f64()
        .unwrap_or(0.0);
    assert!(
        exec_cost >= 0.23,
        "multi-tool executor cost must sum all rounds ($0.24), got {exec_cost}: {st}"
    );
    let exec_in = st["budgets"]["executor"]["inputTokens"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        exec_in, 220_000,
        "multi-tool executor tokens must accumulate across both rounds, got {exec_in}"
    );

    // 3. Defect #6 fix: External `goshcoder auto status` when NO live session is active
    //    must truthfully label PERSISTED state + configured default Manual (NOT "Auto Mode: Manual (active)")!
    let (ok_p, out_p, err_p) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok_p, "external status (persisted) failed: {err_p}");
    assert!(
        out_p.contains("Status source: PERSISTED workspace state"),
        "must label persisted state truthfully:\n{out_p}"
    );
    assert!(
        !out_p.contains("Auto Mode: Manual (active)"),
        "must never falsely claim Manual (active):\n{out_p}"
    );
    assert!(
        out_p.contains("decisions task "),
        "decision counters must clearly distinguish task vs session scope:\n{out_p}"
    );

    // 4. Write a fresh LIVE snapshot owned by our own live PID and verify external
    //    `goshcoder auto status` truthfully reports the LIVE Full Auto team!
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    fs::write(
        sb.live_snapshot_path(),
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "pid": std::process::id(),
            "startedAtMs": now_ms - 10_000,
            "updatedAtMs": now_ms,
            "workspaceRoot": sb.workspace.display().to_string(),
            "sessionId": "live-sess-1",
            "effectiveMode": "Full Auto",
            "modeSource": "cli-override",
            "phase": "Hardening",
            "activeProfile": "hardening",
            "paused": false,
            "executor": "claude-code/claude-opus-5-5",
            "advisor": "openrouter/google/gemini-neon",
            "arbitrator": "muse-code/muse-wonder-full",
            "decisionEngine": "typesafe/jev-1.14-20261014",
            "summarizer": "openrouter/anthropic/claude-haiku-5-5",
            "ralphSummary": "suspended during hardening",
            "roles": [{
                "role": "Advisor",
                "model": "Gemini Neon",
                "reasoning": "XHIGH",
                "state": "consulting-advisor",
                "detail": "Reviewing hardening",
                "startedAtMs": now_ms - 5_000
            }],
            "accounting": {
                "executorTaskMeteredUsd": 0.0,
                "executorSubscriptionBacked": true,
                "advisorTaskMeteredUsd": 1.25,
                "decisionEngineTaskMeteredUsd": 0.01,
                "totalKnownMeteredTaskUsd": 1.26,
                "currentSessionMeteredUsd": 1.25,
                "sessionCumulativeTokens": 150000
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let (ok_l, out_l, err_l) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok_l, "external status (live) failed: {err_l}");
    assert!(
        out_l.contains("Status source: LIVE session"),
        "must report LIVE session source:\n{out_l}"
    );
    assert!(
        out_l.contains("Auto Mode: Full Auto (active)"),
        "must report LIVE Full Auto mode instead of global Manual default:\n{out_l}"
    );
    assert!(
        out_l.contains("claude-code/claude-opus-5-5")
            && out_l.contains("openrouter/google/gemini-neon"),
        "must display LIVE active team:\n{out_l}"
    );
}

// ===========================================================================
// 9. Bounded Mandatory Review Cycles & Genuine Technical Deadlock Arbitration
//    (Section 13: repeated identical objections respect maxRevisionRounds;
//     genuine technical deadlock invokes independent arbitrator)
// ===========================================================================
#[test]
fn v233_bounded_mandatory_review_respects_max_revision_rounds() {
    let sb = Sandbox::new("bounded-reviews");
    let adv_calls = Arc::new(AtomicUsize::new(0));
    let adv_calls_h = Arc::clone(&adv_calls);
    let arb_calls = Arc::new(AtomicUsize::new(0));
    let arb_calls_h = Arc::clone(&arb_calls);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "audit_needed", 0.95),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs_str = req["messages"].to_string();
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            if model == "wonder-full" {
                arb_calls_h.fetch_add(1, Ordering::SeqCst);
                if !msgs_str.contains("Step 2 of 2")
                    && msgs_str.contains("deliberately not been shown")
                {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Step 1 independent arbitration analysis.",
                            None,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Independent assessment\nTechnical deadlock resolved.\n\n\
                         2. Binding decision\nEscalate to user for final architectural call.\n\n\
                         3. Required actions\nPause for user input.\n\n\
                         4. Confidence\nhigh\n\n\
                         5. Arbitration outcome\nescalate_to_user\n",
                        None,
                    ),
                );
            }
            if model == "opus-high"
                && (msgs_str.contains("deliberately not been shown")
                    || msgs_str.contains("Step 2 of 2")
                    || msgs_str.contains("Recommendation status"))
            {
                if !msgs_str.contains("Step 2 of 2")
                    && msgs_str.contains("deliberately not been shown")
                {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(model, "Step 1 independent audit objection.", None),
                    );
                }
                adv_calls_h.fetch_add(1, Ordering::SeqCst);
                // Always return the SAME revise objection to test bounded revision limit!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Assessment\nStill requires architectural revision.\n\n\
                         2. Risks and blind spots\n- Lockless ring buffer ordering remains contested.\n\n\
                         3. Concrete recommendations\n- Switch to explicit spinlock barrier.\n\n\
                         4. Verification\n- Stress test SMP ordering.\n\n\
                         5. Confidence\nhigh\n\n\
                         6. Recommendation status\nrevise\n",
                        None,
                    ),
                );
            }
            // Auditor keeps resubmitting valid structured result each round
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(
                    model,
                    "Audit revision submitted.\n```goshcoder-audit-result-v1\n\
                     {\"scopeReviewed\":[\"kernel/nvme.c\"],\"completionStatus\":\"completed-with-confirmed-findings\",\
                     \"requiresHardening\":true,\"confirmedFindings\":[{\"findingId\":\"F-01\",\"severity\":\"high\",\
                     \"summary\":\"SMP ring barrier\",\"affectedComponents\":[\"kernel/nvme.c\"],\
                     \"evidence\":\"kernel/nvme.c:1\",\"requiredCorrectiveWork\":\"Add memory fence\",\
                     \"verificationRequirements\":[\"smp test\"],\"blocking\":true}],\
                     \"suspectedFindings\":[],\"roadmapRecommendations\":[]}\n```",
                    None,
                ),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, true, 2, 15)).unwrap(),
    );
    write_advisor_config(&sb, 2, 30);

    let st_path = sb.auto_state_path();
    fs::create_dir_all(st_path.parent().unwrap()).unwrap();
    fs::write(
        &st_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "independent-audit-stage-2",
            "activeProfile": "independent-audit",
            "returnProfile": "sustained",
            "originalObjective": "Audit SMP locking"
        }))
        .unwrap(),
    )
    .unwrap();

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/neon-xhigh",
            "Complete audit stage 2",
        ],
        &[],
    );
    assert!(
        !ok,
        "exhausted revision rounds must pause explicitly:\n{err}"
    );
    let total_adv = adv_calls.load(Ordering::SeqCst);
    assert_eq!(
        total_adv, 2,
        "mandatory audit review MUST execute EXACTLY 2 revision rounds bounded by maxRevisionRounds=2 (got {total_adv} advisor calls)"
    );
    let st = sb.read_auto_state();
    assert_eq!(st["paused"].as_bool(), Some(true));
    let pause_reason = st["pauseReason"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        pause_reason.contains("arbitration #1") || pause_reason.contains("standoff"),
        "expected pauseReason to document bounded standoff/arbitration escalation (not an unrelated advisor failure), got: {pause_reason:?}"
    );
}

// ===========================================================================
// 10. Delayed Advisor, Advisor Timeout & Authorized Substitute Advisor
// ===========================================================================
#[test]
fn v233_delayed_advisor_timeout_triggers_authorized_substitute() {
    let sb = Sandbox::new("advisor-timeout-substitute");
    let sub_called = Arc::new(AtomicBool::new(false));
    let sub_called_h = Arc::clone(&sub_called);
    let exec_step = Arc::new(AtomicUsize::new(0));
    let exec_step_h = Arc::clone(&exec_step);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "hardening_verified", 0.92),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            let msgs_str = req["messages"].to_string();
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            if model == "neon-xhigh" {
                // Primary advisor times out / becomes unavailable -> triggers authorized substitute!
                thread::sleep(Duration::from_millis(120));
                return (
                    503,
                    "application/json".to_owned(),
                    vec![],
                    r#"{"error":{"message":"request timed out on primary advisor"}}"#.to_owned(),
                );
            }
            if model == "wonder-full" {
                // Authorized substitute advisor answers after short delay!
                sub_called_h.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(120));
                if !msgs_str.contains("Step 2 of 2")
                    && msgs_str.contains("deliberately not been shown")
                {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        vec![],
                        sse_text_with_usage(
                            model,
                            "Step 1 substitute independent check: F-01 resolved and verified.",
                            None,
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(
                        model,
                        "1. Assessment\nSubstitute advisor verified F-01 fix.\n\n\
                         2. Risks and blind spots\nNone.\n\n\
                         3. Concrete recommendations\nProceed.\n\n\
                         4. Verification\nFresh python3 check passed.\n\n\
                         5. Confidence\nhigh\n\n\
                         6. Recommendation status\nproceed\n",
                        None,
                    ),
                );
            }
            let n = exec_step_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[
                            (
                                "tc-sub-1",
                                "bash",
                                json!({"command": "python3 -c \"print('VERIFIED_SUB')\""}),
                            ),
                            (
                                "tc-sub-2",
                                "resolve_audit_findings",
                                json!({
                                    "resolvedFindingIds": ["F-01"],
                                    "resolutionEvidence": "Verified pass"
                                }),
                            ),
                        ],
                        None,
                    ),
                );
            }
            if n == 1 {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_tool_calls_with_usage(
                        model,
                        &[(
                            "tc-sub-3",
                            "consult_advisor",
                            json!({
                                "category": "final_verification",
                                "reason": "Hardening verification complete",
                                "objective": "Review F-01 resolution",
                                "proposed_approach": "Resolved and verified F-01"
                            }),
                        )],
                        None,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(model, "Substitute advisor approved hardening.", None),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, true, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 1);
    seed_hardening_state(&sb, 1, 0, Some("sustained"), None);

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/opus-high",
            "Complete hardening with primary advisor timeout and authorized substitute",
        ],
        &[],
    );
    assert!(
        ok,
        "authorized substitute advisor recovery after timeout failed:\n{err}"
    );
    assert!(
        sub_called.load(Ordering::SeqCst),
        "authorized substitute arbitrator (wonder-full) must be consulted when primary advisor times out"
    );
    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("implementation"));
}

// ===========================================================================
// 11. Background Job Failure + Session Restart During Hardening / Waiting
//     (Never assumes failed/missing exit succeeded; never duplicates jobs!)
// ===========================================================================
#[test]
fn v233_background_job_failure_and_session_restart_during_hardening() {
    let sb = Sandbox::new("bg-failure-restart");
    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            return (
                200,
                "application/json".to_owned(),
                vec![],
                jev_generic_reply(req, "hardening_verified", 0.95),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-55" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    vec![],
                    sse_text_with_usage(model, &summarizer_json(), None),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                vec![],
                sse_text_with_usage(
                    model,
                    "Inspected restart state; no new tests executed yet.",
                    None,
                ),
            );
        }
        (404, "text/plain".to_owned(), vec![], "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&full_auto_config(&server.addr, false, 3, 15)).unwrap(),
    );
    write_advisor_config(&sb, 3, 30);

    // Seed Hardening state with a persisted background job whose PID already exited
    // while GoshCoder was stopped (dead PID 999999) + 1 open blocking finding.
    let state_path = sb.auto_state_path();
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "hardening",
            "activeProfile": "hardening",
            "returnProfile": "sustained",
            "originalObjective": "Complete hardening after restart",
            "auditFindings": [{
                "id": 1,
                "findingId": "F-01",
                "severity": "critical",
                "summary": "USB 4Kn DMA defect",
                "evidence": "kernel/usb.c:90",
                "blocking": true,
                "resolved": false
            }],
            "activeAudit": {
                "auditId": "audit-recovered-1-1",
                "stage": 2,
                "sourceRevision": "5e17081",
                "scopeReviewed": ["kernel/usb.c"],
                "confirmedFindings": [{
                    "findingId": "F-01",
                    "severity": "critical",
                    "summary": "USB 4Kn DMA defect",
                    "affectedComponents": ["kernel/usb.c"],
                    "evidence": "kernel/usb.c:90",
                    "confirmed": true,
                    "blocking": true,
                    "resolved": false
                }],
                "requiresHardening": true,
                "status": "completed-with-confirmed-findings",
                "submittedVia": "tool",
                "advisorReviewCompleted": true
            },
            "backgroundJobs": [{
                "id": "bg-1",
                "label": "QEMU — USB 4Kn integration",
                "command": "qemu-system-x86_64 usb4kn.img",
                "sessionId": "prev-sess",
                "lifecyclePhase": "hardening",
                "executor": "omni/opus-high",
                "provider": "native-bash",
                "startedAtMs": 1797000000000i64,
                "pid": 999999,
                "status": "running",
                "lastActivityAtMs": 1797000000000i64,
                "timeoutSeconds": 14400,
                "verificationStatus": "pending"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    // Write-capable startup (`auto history`) reconciles the dead PID WITHOUT fabricating `passed`
    // and WITHOUT duplicating `bg-1`, while read-only `auto status` reports the reconciled state!
    let (ok_rec, _, err_rec) = sb.run_cli(&["auto", "history"], &[]);
    assert!(
        ok_rec,
        "auto history restart reconciliation failed: {err_rec}"
    );
    let (ok_st, out_st, err_st) = sb.run_cli(&["auto", "status"], &[]);
    assert!(ok_st, "auto status after restart failed: {err_st}");
    assert!(out_st.contains("Persisted lifecycle phase: Hardening"));
    let st_reconciled = sb.read_auto_state();
    let jobs = st_reconciled["backgroundJobs"]
        .as_array()
        .expect("backgroundJobs array");
    assert_eq!(jobs.len(), 1, "restart must NOT duplicate background jobs");
    assert_eq!(
        jobs[0]["verificationStatus"].as_str(),
        Some("unconfirmed"),
        "dead PID on restart MUST be marked `unconfirmed`, NEVER fabricated as `passed`!"
    );
    assert_eq!(
        st_reconciled["auditFindings"].as_array().map(Vec::len),
        Some(1),
        "open audit findings must survive restart intact"
    );
}
