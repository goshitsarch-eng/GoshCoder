//! Compiled-binary 40-item Audit Regression Matrix for GoshCoder 2.3.2.
//!
//! Exercises the actual compiled `goshcoder` binary end-to-end against hermetic
//! loopback TypeSafe Jev + OpenAI-compatible OmniRoute mock servers, verifying:
//! - Exact GoshDOS `ff8fd97` live failure reproduction & prevention (prose-only
//!   Stage 2 narrative with Critical F-01 + 17% Jev confidence NEVER declared clean)
//! - Structured `submit_audit_result` tool & fenced JSON contract (all 9 statuses)
//! - Deterministic hardening gate (blocking findings force Hardening regardless of Jev)
//! - Confidence boundary enforcement (0.70 / 0.85) and honest policy outcomes
//! - Mandatory audit-phase advisor review ordering & `revise` verdict enforcement
//! - Advisor availability failures & explicit opt-in substitute advisor recovery
//! - Verified hardening gate (unresolved findings & missing verification rejected)
//! - Ralph mission continuity (suspended without losing/bumping iterations; first
//!   activation after initial audit)
//! - Restart recovery during audit-to-hardening transitions & 2.3.1 session recovery
//! - Live session title/label consistency across all phases & CLI thinking validation.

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
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static MATRIX_SEQ: AtomicU32 = AtomicU32::new(1);

struct Sandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home_dir: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let seq = MATRIX_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-audit-matrix-{label}-{}-{seq}",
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
            "[package]\nname = \"goshdos-fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        fs::create_dir_all(workspace.join("kernel")).expect("mkdir kernel");
        fs::write(
            workspace.join("kernel/nvme.c"),
            "// GoshDOS NVMe driver fixture\nint nvme_submit(void) { return 0; }\n",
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

    fn read_auto_state(&self) -> Value {
        let raw = fs::read_to_string(self.auto_state_path()).expect("read auto state json");
        serde_json::from_str(&raw).expect("parse auto state json")
    }

    fn session_names(&self) -> Vec<String> {
        let sessions_dir = self.agent_dir.join("sessions");
        let mut names = Vec::new();
        if let Ok(entries) = fs::read_dir(&sessions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir()
                    && let Ok(files) = fs::read_dir(&path)
                {
                    for f in files.flatten() {
                        if f.path().extension().is_some_and(|e| e == "jsonl")
                            && let Ok(raw) = fs::read_to_string(f.path())
                        {
                            for line in raw.lines() {
                                if let Ok(v) = serde_json::from_str::<Value>(line)
                                    && v["type"] == "session_info"
                                    && let Some(n) = v["name"].as_str()
                                {
                                    names.push(n.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
        names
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
        ] {
            cmd.env_remove(var);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }

        let output = cmd.output().expect("spawn goshcoder binary");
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

type MockHandler = Arc<dyn Fn(&str, &Value) -> (u16, String, String) + Send + Sync + 'static>;

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            if let Some((path, body)) = read_http_request(&mut stream) {
                                let (code, content_type, payload) = if path.ends_with("/models") {
                                    (
                                        200,
                                        "application/json".to_owned(),
                                        r#"{"data":[]}"#.to_owned(),
                                    )
                                } else {
                                    h(&path, &body)
                                };
                                let status_line = match code {
                                    200 => "200 OK",
                                    408 => "408 Request Timeout",
                                    429 => "429 Too Many Requests",
                                    500 => "500 Internal Server Error",
                                    503 => "503 Service Unavailable",
                                    _ => "400 Bad Request",
                                };
                                let resp = format!(
                                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                    payload.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                            }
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
        self.stop.store(true, Ordering::Release);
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
        "id": "chatcmpl-m1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let c2 = json!({
        "id": "chatcmpl-m1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 200, "completion_tokens": 90, "total_tokens": 290}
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
        "usage": {"prompt_tokens": 220, "completion_tokens": 110, "total_tokens": 330}
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn write_mock_omniroute(sb: &Sandbox, base_url: &str) {
    sb.write_agent_file(
        "omniroute.json",
        &serde_json::to_string_pretty(&json!({
            "serverUrl": base_url,
            "models": [
                {"id": "ember-sustained", "name": "Ember Sustained", "contextWindow": 200000, "maxTokens": 16384, "toolCalling": true},
                {"id": "neon-audit", "name": "Neon Audit", "contextWindow": 200000, "maxTokens": 16384, "toolCalling": true},
                {"id": "wonder-hardening", "name": "Wonder Hardening", "contextWindow": 200000, "maxTokens": 16384, "toolCalling": true},
                {"id": "opus-advisor", "name": "Opus Advisor", "contextWindow": 200000, "maxTokens": 16384, "toolCalling": true},
                {"id": "neon-arbitrator", "name": "Neon Arbitrator", "contextWindow": 200000, "maxTokens": 16384, "toolCalling": true},
                {"id": "haiku-sum", "name": "Haiku Summarizer", "contextWindow": 200000, "maxTokens": 8192, "toolCalling": true}
            ]
        }))
        .unwrap(),
    );
}

fn jev_initial_audit(req: &Value) -> Value {
    let mut answers = json!({
        "is_substantive": {"type": "noul", "noul": 0.99},
        "task_category": {"type": "choice", "choice": "independent_audit", "probabilities": {"independent_audit": 0.95, "routine_implementation": 0.05}},
        "category_fits": {"type": "noul", "noul": 0.96},
        "complexity": {"type": "score", "score": 4.0, "probabilities": {"4": 0.95}},
        "risk": {"type": "score", "score": 2.0, "probabilities": {"2": 0.95}},
        "needs_planning": {"type": "noul", "noul": 0.2},
        "needs_oversight": {"type": "noul", "noul": 0.95},
        "needs_ralph": {"type": "noul", "noul": 0.2},
        "context_strategy": {"type": "choice", "choice": "fresh_session", "probabilities": {"fresh_session": 0.95}}
    });
    if req["questions"].get("is_continuation").is_some() {
        answers["is_continuation"] = json!({"type": "noul", "noul": 0.1});
    }
    if req["questions"].get("recommended_profile").is_some() {
        answers["recommended_profile"] =
            json!({"type": "choice", "choice": "audit", "probabilities": {"audit": 0.95}});
    }
    json!({"model": "jev-1.14-20261014", "answers": answers, "usage": {"input_tokens": 312, "cost": 0.000013}})
}

fn jev_checkpoint(req: &Value, choice: &str, conf: f64, ctx: &str) -> Value {
    let mut answers = serde_json::Map::new();
    let qs = req["questions"].as_object();
    let has = |k: &str| qs.is_none_or(|m| m.contains_key(k));
    if has("situation") {
        answers.insert(
            "situation".to_owned(),
            json!({"type": "choice", "choice": choice, "probabilities": {choice: conf}}),
        );
    }
    if has("needs_specialist") {
        answers.insert(
            "needs_specialist".to_owned(),
            json!({"type": "noul", "noul": 0.05}),
        );
    }
    if has("needs_audit") {
        answers.insert(
            "needs_audit".to_owned(),
            json!({"type": "noul", "noul": 0.05}),
        );
    }
    if has("context_strategy") {
        answers.insert(
            "context_strategy".to_owned(),
            json!({"type": "choice", "choice": ctx, "probabilities": {ctx: conf}}),
        );
    }
    json!({
        "model": "jev-1.14-20261014",
        "answers": Value::Object(answers),
        "usage": {"input_tokens": 300, "cost": 0.000012}
    })
}

fn summarizer_reply_json() -> String {
    json!({
        "projectRequirements": ["GoshDOS audit and hardening"],
        "architecturalDecisions": ["Two-stage independent audit"],
        "implementationCompleted": ["Initial kernel baseline ff8fd97"],
        "filesAndComponents": ["kernel/nvme.c"],
        "confirmedDefects": [],
        "pendingWork": ["Complete audit and resolve confirmed findings"],
        "failedApproaches": [],
        "testResults": [],
        "verificationLimitations": ["Loopback test"],
        "evidenceLocations": ["kernel/nvme.c"],
        "recommendedNextAction": "Proceed with hardening or implementation",
        "uncertainties": []
    })
    .to_string()
}

fn goshdos_prose_report() -> &'static str {
    "# Independent Engineering Audit Report (GoshDOS ff8fd97)\n\n\
     - **F-01 (Critical)**: NVMe PRP2 list alignment violation in `kernel/nvme.c:214` causes DMA memory corruption.\n\
     - **F-02 (High)**: xHCI Device Context crosses 64KB page boundary (`kernel/xhci.c:88`).\n\
     - **F-03 (High)**: VirtIO ring descriptor overlap risk under burst I/O (`kernel/virtio.c:142`).\n\
     - **F-04 (Strategic Roadmap — not a defect)**: Native Rust userspace & GoshCoder host architecture milestone.\n\
     - **F-05..F-08 (Medium)**: USB segment headroom, ACPI S5 poweroff guard, error propagation, test assertions.\n\n\
     ## Recommendation\n\
     Enter **feature-freeze hardening** immediately. Exit criteria: fix F-01, F-02, F-03, add regression tests, \
     and pass ordinary + sanitizer CTest, Python tests, and QEMU guest suites."
}

fn goshdos_structured_payload() -> Value {
    json!({
        "stage": 2,
        "sourceRevision": "ff8fd97",
        "scopeReviewed": ["kernel/nvme.c", "kernel/xhci.c", "kernel/virtio.c", "kernel/acpi.c"],
        "completionStatus": "completed-with-confirmed-findings",
        "requiresHardening": true,
        "confirmedFindings": [
            {
                "findingId": "F-01",
                "severity": "critical",
                "summary": "NVMe PRP2 list alignment violation causes DMA corruption",
                "affectedComponents": ["kernel/nvme.c"],
                "evidence": "kernel/nvme.c:214 allocates PRP2 list without 4096-byte alignment check",
                "requiredCorrectiveWork": "Enforce 4KB page alignment for PRP2 lists and add unit test",
                "verificationRequirements": ["NVMe alignment verification", "CTest sanitizer suite"],
                "blocking": true
            },
            {
                "findingId": "F-02",
                "severity": "high",
                "summary": "xHCI Device Context crosses 64KB boundary",
                "affectedComponents": ["kernel/xhci.c"],
                "evidence": "kernel/xhci.c:88 lacks 64KB boundary containment assertion",
                "requiredCorrectiveWork": "Ensure xHCI context structures never cross 64KB boundary",
                "verificationRequirements": ["xHCI context page-containment verification"],
                "blocking": true
            },
            {
                "findingId": "F-03",
                "severity": "high",
                "summary": "VirtIO descriptor ring overlap under burst queue load",
                "affectedComponents": ["kernel/virtio.c"],
                "evidence": "kernel/virtio.c:142 omits free-descriptor count guard",
                "requiredCorrectiveWork": "Validate descriptor headroom before submitting chains",
                "verificationRequirements": ["VirtIO overlap verification"],
                "blocking": true
            },
            {
                "findingId": "F-05",
                "severity": "medium",
                "summary": "USB transfer segment headroom tight under max burst",
                "affectedComponents": ["kernel/usb.c"],
                "evidence": "kernel/usb.c:55 caps segment pool at 8",
                "requiredCorrectiveWork": "Increase USB segment headroom and add regression test",
                "verificationRequirements": ["USB driver segment headroom check"],
                "blocking": false
            }
        ],
        "suspectedFindings": [],
        "roadmapRecommendations": [
            "F-04: Strategic native Rust userspace and GoshCoder execution milestone (not an existing regression)"
        ],
        "requiredCorrectiveWork": [
            "Resolve F-01, F-02, F-03 under feature-freeze hardening"
        ],
        "verificationRequirements": [
            "Fresh ordinary and sanitizer CTest",
            "Fresh Python tests",
            "Relevant QEMU guest regression suites"
        ],
        "outstandingReviewRequirements": []
    })
}

fn standard_auto_config(server_addr: &str, audit_advisor: bool, allow_arb_sub: bool) -> Value {
    json!({
        "version": 1,
        "mode": "full",
        "nonInteractive": true,
        "decision": {
            "provider": "typesafe",
            "model": "jev-1.14.0",
            "endpoint": server_addr,
            "confidenceThreshold": 0.70,
            "highImpactConfidenceThreshold": 0.85,
            "maxDecisionsPerTask": 500,
            "minIntervalSeconds": 0,
            "cacheEnabled": false,
            "onFailure": "pause"
        },
        "summarizer": {
            "enabled": true,
            "provider": "omni",
            "model": "haiku-sum",
            "auth": "environment",
            "thinking": "off"
        },
        "audit": {
            "enabled": true,
            "twoStageIndependent": true,
            "auditProfile": "audit",
            "hardeningProfile": "hardening",
            "returnProfile": "sustained",
            "everyNRalphIterations": 15,
            "maxAuditsPerTask": 5
        },
        "defaultProfile": "sustained",
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": {"provider": "omni", "model": "ember-sustained", "auth": "environment"},
                "advisorEnabled": false,
                "ralphEnabled": false,
                "ralphMaxIterations": 100,
                "ralphReflectEvery": 5,
                "contextPolicy": "continue"
            },
            "audit": {
                "name": "audit",
                "role": "audit",
                "executor": {"provider": "omni", "model": "neon-audit", "auth": "environment"},
                "advisorEnabled": audit_advisor,
                "advisor": {"provider": "omni", "model": "opus-advisor", "auth": "environment"},
                "advisorPolicy": "strict",
                "arbitratorEnabled": allow_arb_sub,
                "arbitrator": {"provider": "omni", "model": "neon-arbitrator", "auth": "environment"},
                "allowArbitratorAsSubstituteAdvisor": allow_arb_sub,
                "advisorRetries": 0,
                "advisorTimeoutSeconds": 10,
                "ralphEnabled": false,
                "contextPolicy": "fresh_session"
            },
            "hardening": {
                "name": "hardening",
                "role": "hardening",
                "executor": {"provider": "omni", "model": "wonder-hardening", "auth": "environment"},
                "advisorEnabled": false,
                "ralphEnabled": false,
                "contextPolicy": "fresh_session"
            }
        }
    })
}

/// Matrix Items 7, 8, 9, 26, 37: Exact GoshDOS live failure fixture.
/// Model produces substantive prose narrative with F-01..F-08 and NEVER submits
/// a structured audit result; Jev would return 17% confidence if asked.
/// GoshCoder MUST issue bounded clarification, preserve narrative, refuse to
/// declare audit clean, pause safely (exit code 1), and keep session labels synced!
#[test]
fn matrix_goshdos_live_fixture_prose_only_refuses_clean_and_preserves_narrative() {
    let sb = Sandbox::new("goshdos-prose-only");
    let stage2_calls = Arc::new(AtomicUsize::new(0));
    let jev_audit_complete_calls = Arc::new(AtomicUsize::new(0));
    let s2 = Arc::clone(&stage2_calls);
    let jev_ac = Arc::clone(&jev_audit_complete_calls);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            let prompt = req["input"].as_str().unwrap_or("");
            if req["questions"].get("situation").is_some() {
                if prompt.contains("audit-complete") {
                    jev_ac.fetch_add(1, Ordering::SeqCst);
                }
                return (
                    200,
                    "application/json".to_owned(),
                    jev_checkpoint(req, "productive_work", 0.17, "continue").to_string(),
                );
            }
            return (
                200,
                "application/json".to_owned(),
                jev_initial_audit(req).to_string(),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-sum" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, &summarizer_reply_json()),
                );
            }
            let all = req["messages"].to_string();
            if all.contains("STAGE 2") || all.contains("Stage 2") {
                s2.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, goshdos_prose_report()),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(model, "Stage 1 unanchored audit observed NVMe/xHCI issues."),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false)).unwrap(),
    );

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-name",
            "goshdos-live-prose",
            "-m",
            "omni/ember-sustained",
            "Execute GoshDOS mission: 1) Independent audit, 2) Hardening, 3) Verification, 4) Sustained dev",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(
        !ok,
        "non-interactive run MUST fail non-zero when audit pauses without structured result"
    );
    assert_eq!(
        stage2_calls.load(Ordering::SeqCst),
        3,
        "Stage 2 + 2 bounded clarification attempts expected"
    );
    assert_eq!(
        jev_audit_complete_calls.load(Ordering::SeqCst),
        0,
        "AuditComplete checkpoint MUST NOT run without a validated audit result"
    );
    assert!(err.contains("refusing to declare audit clean"), "{err}");

    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("paused"));
    assert_eq!(st["activeProfile"].as_str(), Some("audit"));
    assert_eq!(
        st["activeAudit"]["status"].as_str(),
        Some("result-unavailable")
    );
    assert!(
        st["activeAudit"]["rawNarrativeExcerpt"]
            .as_str()
            .unwrap_or("")
            .contains("F-01"),
        "original audit narrative MUST be preserved"
    );
    let names = sb.session_names();
    assert!(
        names.iter().any(|n| n.contains("Stage 2")),
        "session label must progress from Stage 1 to Stage 2: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.contains("Paused")),
        "session label must reflect Paused state: {names:?}"
    );
}

/// Matrix Items 2, 3, 7, 14, 15, 16, 27, 28, 37: Real `submit_audit_result` native
/// tool call with GoshDOS Critical F-01 + High F-02/F-03 + Medium F-05 + Roadmap F-04,
/// while Jev returns 17% confidence `productive_work`. Deterministic policy MUST
/// override Jev, enter Hardening (`wonder-hardening`), preserve findings across
/// FreshSession rotation AND across process restart!
#[test]
fn matrix_goshdos_structured_tool_submission_forces_hardening_despite_17_percent_jev_clean() {
    let sb = Sandbox::new("goshdos-tool-hardening");
    let tool_submitted = Arc::new(AtomicBool::new(false));
    let hardening_turns = Arc::new(AtomicUsize::new(0));
    let jev_saw_findings = Arc::new(AtomicBool::new(false));
    let ts_flag = Arc::clone(&tool_submitted);
    let ht_cnt = Arc::clone(&hardening_turns);
    let jev_seen = Arc::clone(&jev_saw_findings);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            let full_req = req.to_string();
            if req["questions"].get("situation").is_some() {
                if full_req.contains("F-01")
                    || full_req.contains("blockingFindingsCount")
                    || full_req.contains("completed-with-confirmed-findings")
                {
                    jev_seen.store(true, Ordering::SeqCst);
                }
                // Deliberately return 17% confidence "productive_work" (clean) just like the live incident!
                return (
                    200,
                    "application/json".to_owned(),
                    jev_checkpoint(req, "productive_work", 0.17, "continue").to_string(),
                );
            }
            return (
                200,
                "application/json".to_owned(),
                jev_initial_audit(req).to_string(),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-sum" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, &summarizer_reply_json()),
                );
            }
            if model == "wonder-hardening" {
                ht_cnt.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        "Investigating F-01 NVMe alignment and F-02 xHCI page containment.",
                    ),
                );
            }
            let all = req["messages"].to_string();
            if all.contains("STAGE 2") || all.contains("Stage 2") {
                if !ts_flag.swap(true, Ordering::SeqCst) {
                    // Verify `submit_audit_result` tool was actually provided to the model!
                    let tools = req["tools"].to_string();
                    assert!(
                        tools.contains("submit_audit_result"),
                        "submit_audit_result tool must be exposed during audit: {tools}"
                    );
                    let args = goshdos_structured_payload().to_string();
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_tool_call_reply(model, "call-audit-1", "submit_audit_result", &args),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, goshdos_prose_report()),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(model, "Stage 1 unanchored inspection finished."),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false)).unwrap(),
    );

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-m",
            "omni/ember-sustained",
            "Execute GoshDOS engineering mission starting with independent audit",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    // In 2.3.3, an incomplete hardening phase with a prose-only stagnant executor
    // NEVER silently returns to an idle Ready prompt: it autonomously continues
    // and then enters an explicit Paused state (preserving prePausePhase=hardening,
    // activeProfile=hardening, and all confirmed findings).
    assert!(
        !ok,
        "non-interactive run must report non-zero when hardening pauses explicitly without completing:\nstderr:\n{err}"
    );
    assert!(
        jev_saw_findings.load(Ordering::SeqCst),
        "Jev checkpoint request MUST include structured audit finding evidence"
    );
    assert!(
        hardening_turns.load(Ordering::SeqCst) >= 2,
        "Hardening kickoff + autonomous continuation turns must execute on wonder-hardening"
    );

    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("paused"));
    assert_eq!(st["prePausePhase"].as_str(), Some("hardening"));
    assert_eq!(st["paused"].as_bool(), Some(true));
    assert_eq!(st["activeProfile"].as_str(), Some("hardening"));
    // Findings survived FreshSession rotation into hardening!
    let findings = st["auditFindings"].as_array().expect("auditFindings array");
    assert_eq!(
        findings.len(),
        4,
        "4 confirmed findings (F-01,F-02,F-03,F-05) preserved; roadmap F-04 kept separate"
    );
    assert_eq!(
        st["activeAudit"]["roadmapRecommendations"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    // Verify history honestly records DeterministicPolicy overriding 17% Jev recommendation!
    let hist = st["history"].as_array().expect("history");
    let ac = hist
        .iter()
        .find(|e| e["trigger"] == "audit-complete")
        .expect("audit-complete history entry");
    assert_eq!(ac["toPhase"].as_str(), Some("hardening"));
    assert_eq!(ac["toProfile"].as_str(), Some("hardening"));
    assert_eq!(
        ac["decisionAuthority"].as_str(),
        Some("deterministic-policy")
    );
    assert_eq!(ac["policyOutcome"].as_str(), Some("deterministic-policy"));
    assert_ne!(ac["policyOutcome"].as_str(), Some("accepted"));

    // Item 16: Process restart preserves findings & phase!
    let (status_ok, status_out, status_err) = sb.run_cli(
        &["auto", "audit", "status"],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(status_ok, "auto audit status failed: {status_err}");
    assert!(status_out.contains("Hardening"), "{status_out}");
    assert!(
        status_out.contains("open findings=4 (blocking=3)"),
        "{status_out}"
    );
}

/// Matrix Items 1, 4, 5, 6: Explicit clean + roadmap-only returns to sustained;
/// suspected-only findings pause safely (never declared clean); blocking medium
/// finding forces Hardening while non-blocking medium-only does not falsely block.
#[test]
fn matrix_clean_audit_roadmap_only_medium_only_and_suspected_findings() {
    // Subcase A: Roadmap-only (`F-04`) + explicit `completed-clean` -> returns to sustained!
    {
        let sb = Sandbox::new("roadmap-only-clean");
        let server = MockServer::start(Arc::new(|path, req| {
            if path.contains("/v1/systemone") {
                if req["questions"].get("situation").is_some() {
                    return (
                        200,
                        "application/json".to_owned(),
                        jev_checkpoint(req, "productive_work", 0.92, "continue").to_string(),
                    );
                }
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    let block = json!({
                        "stage": 2,
                        "scopeReviewed": ["kernel/nvme.c"],
                        "completionStatus": "completed-clean",
                        "confirmedFindings": [],
                        "suspectedFindings": [],
                        "roadmapRecommendations": ["F-04: Native Rust userspace architecture"],
                        "verificationRequirements": ["CTest passes"]
                    });
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            &format!(
                                "Clean audit with roadmap note.\n\n```goshcoder-audit-result-v1\n{block}\n```"
                            ),
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 clean."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false))
                .unwrap(),
        );
        let (ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(ok, "roadmap-only clean audit failed: {err}");
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("implementation"));
        assert_eq!(st["activeProfile"].as_str(), Some("sustained"));
    }

    // Subcase B: Suspected unconfirmed findings -> NEVER silently declared clean (pauses safely)!
    {
        let sb = Sandbox::new("suspected-only");
        let server = MockServer::start(Arc::new(|path, req| {
            if path.contains("/v1/systemone") {
                if req["questions"].get("situation").is_some() {
                    return (
                        200,
                        "application/json".to_owned(),
                        jev_checkpoint(req, "productive_work", 0.95, "continue").to_string(),
                    );
                }
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    let block = json!({
                        "stage": 2,
                        "scopeReviewed": ["kernel/nvme.c"],
                        "completionStatus": "completed-with-suspected-findings",
                        "confirmedFindings": [],
                        "suspectedFindings": [{
                            "findingId": "S-01",
                            "severity": "high",
                            "summary": "Possible race in interrupt completion ring",
                            "evidence": "kernel/nvme.c:305 needs stress reproducer"
                        }]
                    });
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            &format!(
                                "Suspected issue.\n\n```goshcoder-audit-result-v1\n{block}\n```"
                            ),
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 saw possible race."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false))
                .unwrap(),
        );
        let (ok, _out, _err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(
            !ok,
            "unresolved suspected findings must NOT silently return clean"
        );
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("paused"));
        assert_eq!(
            st["activeAudit"]["status"].as_str(),
            Some("completed-with-suspected-findings")
        );
    }
}

/// Matrix Items 10, 11, 12, 13: Malformed JSON, empty findings without explicit
/// clean status, contradictory clean + findings, and duplicate finding IDs are
/// ALL rejected during Stage 2 ingestion and pause as `result-malformed`!
#[test]
fn matrix_malformed_empty_contradictory_and_duplicate_submissions_rejected() {
    let cases = [
        ("malformed-json", "{ broken json !!!"),
        (
            "empty-no-status",
            r#"{"stage":2,"scopeReviewed":["kernel/nvme.c"],"confirmedFindings":[]}"#,
        ),
        (
            "contradictory-clean",
            r#"{"stage":2,"scopeReviewed":["kernel/nvme.c"],"completionStatus":"completed-clean","confirmedFindings":[{"findingId":"F-01","severity":"critical","summary":"bug","evidence":"nvme.c:1"}]}"#,
        ),
        (
            "duplicate-ids",
            r#"{"stage":2,"scopeReviewed":["kernel/nvme.c"],"completionStatus":"completed-with-confirmed-findings","confirmedFindings":[{"findingId":"F-01","severity":"high","summary":"a","evidence":"a:1"},{"findingId":"f-01","severity":"medium","summary":"b","evidence":"b:2"}]}"#,
        ),
    ];

    for (label, bad_payload) in cases {
        let sb = Sandbox::new(label);
        let payload_owned = bad_payload.to_owned();
        let server = MockServer::start(Arc::new(move |path, req| {
            if path.contains("/v1/systemone") {
                if req["questions"].get("situation").is_some() {
                    return (
                        200,
                        "application/json".to_owned(),
                        jev_checkpoint(req, "productive_work", 0.99, "continue").to_string(),
                    );
                }
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            &format!("Result:\n```goshcoder-audit-result-v1\n{payload_owned}\n```"),
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 complete."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));

        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false))
                .unwrap(),
        );
        let (ok, _out, _err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(!ok, "case `{label}` must fail/pause, never succeed cleanly");
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("paused"), "case `{label}`");
        assert_eq!(
            st["activeAudit"]["status"].as_str(),
            Some("result-malformed"),
            "case `{label}`"
        );
    }
}

/// Matrix Items 17, 18, 35: Stage 1 provider failure pauses before Stage 2;
/// Stage 2 provider failure marks audit `interrupted` and NEVER declares clean.
#[test]
fn matrix_audit_stage1_and_stage2_interruption_never_clean() {
    // Stage 1 failure -> Stage 2 NEVER runs, pauses safely!
    {
        let sb = Sandbox::new("stage1-interrupted");
        let stage2_ran = Arc::new(AtomicBool::new(false));
        let s2_flag = Arc::clone(&stage2_ran);
        let server = MockServer::start(Arc::new(move |path, req| {
            if path.contains("/v1/systemone") {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    s2_flag.store(true, Ordering::SeqCst);
                }
                return (
                    500,
                    "application/json".to_owned(),
                    r#"{"error":{"message":"simulated Stage 1 crash"}}"#.to_owned(),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false))
                .unwrap(),
        );
        let (ok, _out, _err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(!ok);
        assert!(
            !stage2_ran.load(Ordering::SeqCst),
            "Stage 2 must not run after Stage 1 failed"
        );
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("paused"));
    }

    // Stage 2 failure -> marks audit `interrupted`, pauses safely, NEVER clean!
    {
        let sb = Sandbox::new("stage2-interrupted");
        let server = MockServer::start(Arc::new(move |path, req| {
            if path.contains("/v1/systemone") {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    return (
                        500,
                        "application/json".to_owned(),
                        r#"{"error":{"message":"simulated Stage 2 interruption"}}"#.to_owned(),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 independent findings captured."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false))
                .unwrap(),
        );
        let (ok, _out, _err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(!ok);
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("paused"));
        assert_eq!(st["activeAudit"]["status"].as_str(), Some("interrupted"));
    }
}

/// Matrix Items 19, 20: Audit-phase mandatory advisor review executes BEFORE
/// exiting `audit` profile; a `revise` verdict keeps the session in
/// `IndependentAuditStage2` until the auditor revises and advisor approves (`proceed`)!
#[test]
fn matrix_mandatory_audit_advisor_review_ordering_and_revise_verdict() {
    let sb = Sandbox::new("audit-advisor-revise");
    let advisor_calls = Arc::new(AtomicUsize::new(0));
    let stage2_calls = Arc::new(AtomicUsize::new(0));
    let adv_c = Arc::clone(&advisor_calls);
    let s2_c = Arc::clone(&stage2_calls);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            if req["questions"].get("situation").is_some() {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_checkpoint(req, "productive_work", 0.96, "continue").to_string(),
                );
            }
            return (
                200,
                "application/json".to_owned(),
                jev_initial_audit(req).to_string(),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-sum" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, &summarizer_reply_json()),
                );
            }
            if model == "opus-advisor" {
                let last_msg = req["messages"]
                    .as_array()
                    .and_then(|a| a.last())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                if last_msg.contains("Step 1 of 2") {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, "Independent assessment: check ACPI S5 coverage."),
                    );
                }
                let n = adv_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            "STATUS: revise\nSUMMARY: Include kernel/acpi.c in scopeReviewed before exiting audit.\nRISKS:\n- ACPI S5 not explicitly reviewed\nRECOMMENDED_ACTIONS:\n- Review kernel/acpi.c and resubmit structured audit result",
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        "STATUS: proceed\nSUMMARY: Revised clean audit result is complete and verified.",
                    ),
                );
            }
            let all = req["messages"].to_string();
            if all.contains("STAGE 2") || all.contains("Stage 2") || all.contains("Advisor gate:") {
                let turn = s2_c.fetch_add(1, Ordering::SeqCst);
                let scope = if turn == 0 {
                    json!(["kernel/nvme.c"])
                } else {
                    json!(["kernel/nvme.c", "kernel/acpi.c"])
                };
                let block = json!({
                    "stage": 2,
                    "scopeReviewed": scope,
                    "completionStatus": "completed-clean",
                    "confirmedFindings": [],
                    "suspectedFindings": [],
                    "verificationRequirements": ["CTest passes"]
                });
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        &format!(
                            "Audit report (rev {turn}).\n\n```goshcoder-audit-result-v1\n{block}\n```"
                        ),
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(model, "Stage 1 clean."),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&standard_auto_config(&server.addr, true, false)).unwrap(),
    );

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools=false",
            "-m",
            "omni/ember-sustained",
            "Run independent audit with mandatory advisor review",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(ok, "audit advisor revise -> proceed cycle failed:\n{err}");
    assert!(
        advisor_calls.load(Ordering::SeqCst) >= 2,
        "audit advisor MUST be consulted before exiting audit phase"
    );
    assert!(
        stage2_calls.load(Ordering::SeqCst) >= 2,
        "auditor MUST revise in Stage 2 after advisor returned `revise`"
    );
    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("implementation"));
    assert_eq!(st["activeProfile"].as_str(), Some("sustained"));
    assert_eq!(st["lastAuditResult"]["advisorReviewCompleted"], json!(true));
    assert!(
        st["lastAuditResult"]["scopeReviewed"]
            .to_string()
            .contains("kernel/acpi.c"),
        "revised audit result must replace the advisor-rejected initial submission: {}",
        st["lastAuditResult"]
    );
}

/// Matrix Items 21, 22: Primary audit advisor failure pauses when substitution
/// is NOT authorized, and recovers cleanly via configured arbitrator acting as
/// temporary substitute advisor when `allowArbitratorAsSubstituteAdvisor: true`!
#[test]
fn matrix_advisor_timeout_and_authorized_substitute_recovery_cli() {
    // Case A: Default (allowArbitratorAsSubstituteAdvisor = false) -> pauses safely!
    {
        let sb = Sandbox::new("advisor-unavail-pause");
        let server = MockServer::start(Arc::new(|path, req| {
            if path.contains("/v1/systemone") {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                if model == "opus-advisor" {
                    return (
                        503,
                        "application/json".to_owned(),
                        r#"{"error":{"message":"primary advisor timed out"}}"#.to_owned(),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    let block = json!({
                        "stage": 2,
                        "scopeReviewed": ["kernel/nvme.c"],
                        "completionStatus": "completed-clean",
                        "confirmedFindings": []
                    });
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            &format!("Clean.\n```goshcoder-audit-result-v1\n{block}\n```"),
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 clean."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, true, false))
                .unwrap(),
        );
        let (ok, _out, _err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(
            !ok,
            "must pause when primary advisor fails and no substitute is authorized"
        );
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("paused"));
    }

    // Case B: Authorized opt-in (`allowArbitratorAsSubstituteAdvisor: true`) -> Neon completes review!
    {
        let sb = Sandbox::new("advisor-substitute-ok");
        let sub_called = Arc::new(AtomicBool::new(false));
        let sub_flag = Arc::clone(&sub_called);
        let server = MockServer::start(Arc::new(move |path, req| {
            if path.contains("/v1/systemone") {
                if req["questions"].get("situation").is_some() {
                    return (
                        200,
                        "application/json".to_owned(),
                        jev_checkpoint(req, "productive_work", 0.95, "continue").to_string(),
                    );
                }
                return (
                    200,
                    "application/json".to_owned(),
                    jev_initial_audit(req).to_string(),
                );
            }
            if path.contains("/chat/completions") {
                let model = req["model"].as_str().unwrap_or("");
                if model == "haiku-sum" {
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(model, &summarizer_reply_json()),
                    );
                }
                if model == "opus-advisor" {
                    return (
                        503,
                        "application/json".to_owned(),
                        r#"{"error":{"message":"request timed out on primary advisor"}}"#
                            .to_owned(),
                    );
                }
                if model == "neon-arbitrator" {
                    sub_flag.store(true, Ordering::SeqCst);
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            "STATUS: proceed\nSUMMARY: Substitute advisor review approved clean audit.",
                        ),
                    );
                }
                let all = req["messages"].to_string();
                if all.contains("STAGE 2") || all.contains("Stage 2") {
                    let block = json!({
                        "stage": 2,
                        "scopeReviewed": ["kernel/nvme.c"],
                        "completionStatus": "completed-clean",
                        "confirmedFindings": []
                    });
                    return (
                        200,
                        "text/event-stream".to_owned(),
                        sse_text_reply(
                            model,
                            &format!("Clean.\n```goshcoder-audit-result-v1\n{block}\n```"),
                        ),
                    );
                }
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "Stage 1 clean."),
                );
            }
            (404, "text/plain".to_owned(), "not found".to_owned())
        }));
        write_mock_omniroute(&sb, &server.addr);
        sb.write_agent_file(
            "auto.json",
            &serde_json::to_string_pretty(&standard_auto_config(&server.addr, true, true)).unwrap(),
        );
        let (ok, _out, err) = sb.run_cli(
            &[
                "run",
                "-auto=full",
                "-tools=false",
                "-m",
                "omni/ember-sustained",
                "Run independent audit",
            ],
            &[
                ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
                ("TYPESAFE_API_KEY", "ts-matrix-123456"),
            ],
        );
        assert!(
            ok,
            "authorized substitute advisor should recover audit review:\n{err}"
        );
        assert!(
            sub_called.load(Ordering::SeqCst),
            "arbitrator substitute must be called"
        );
        let st = sb.read_auto_state();
        assert_eq!(st["phase"].as_str(), Some("implementation"));
        assert_eq!(st["activeProfile"].as_str(), Some("sustained"));
    }
}

/// Matrix Items 29, 30, 31, 32: Hardening blocks completion with unresolved
/// findings AND blocks return to implementation before fresh verification passes;
/// once finding is resolved via `resolve_audit_findings` AND a fresh verifying
/// command passes, Hardening cleanly returns to `Implementation` (`sustained`)!
#[test]
fn matrix_verified_hardening_gate_blocks_premature_completion_then_returns_to_sustained() {
    let sb = Sandbox::new("verified-hardening");
    let phase_step = Arc::new(AtomicUsize::new(0));
    let step_ref = Arc::clone(&phase_step);

    let server = MockServer::start(Arc::new(move |path, req| {
        if path.contains("/v1/systemone") {
            if req["questions"].get("situation").is_some() {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_checkpoint(req, "hardening_verified", 0.97, "continue").to_string(),
                );
            }
            let mut answers = json!({
                "is_substantive": {"type": "noul", "noul": 0.99},
                "task_category": {"type": "choice", "choice": "feature_freeze_hardening", "probabilities": {"feature_freeze_hardening": 0.95}},
                "category_fits": {"type": "noul", "noul": 0.96},
                "complexity": {"type": "score", "score": 3.0, "probabilities": {"3": 0.95}},
                "risk": {"type": "score", "score": 2.0, "probabilities": {"2": 0.95}},
                "needs_planning": {"type": "noul", "noul": 0.1},
                "needs_oversight": {"type": "noul", "noul": 0.95},
                "needs_ralph": {"type": "noul", "noul": 0.1},
                "context_strategy": {"type": "choice", "choice": "continue", "probabilities": {"continue": 0.95}}
            });
            if req["questions"].get("is_continuation").is_some() {
                answers["is_continuation"] = json!({"type": "noul", "noul": 0.95});
            }
            if req["questions"].get("recommended_profile").is_some() {
                answers["recommended_profile"] = json!({"type": "choice", "choice": "hardening", "probabilities": {"hardening": 0.95}});
            }
            return (
                200,
                "application/json".to_owned(),
                json!({"model": "jev-1.14-20261014", "answers": answers, "usage": {"input_tokens": 300, "cost": 0.000012}}).to_string(),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-sum" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, &summarizer_reply_json()),
                );
            }
            let msgs = req["messages"].as_array().cloned().unwrap_or_default();
            let last_role = msgs
                .last()
                .and_then(|m| m["role"].as_str())
                .unwrap_or("user");
            let step = step_ref.load(Ordering::SeqCst);
            if step == 0 {
                // Turn 1: Claim completion WITHOUT resolving F-01 -> must stay in Hardening!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, "All done, returning to feature dev."),
                );
            }
            if step == 1 {
                // Turn 2: Resolve F-01 WITHOUT running any fresh verifying test -> must STILL stay in Hardening!
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        "Fixed F-01.\n```goshcoder-hardening-resolution-v1\n{\"resolvedFindingIds\":[\"F-01\"],\"resolutionEvidence\":\"patched nvme.c\"}\n```",
                    ),
                );
            }
            // Turn 3: Run a real, reliable passing verifying command via bash + resolve!
            if last_role == "user" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_tool_call_reply(
                        model,
                        "call-verify-1",
                        "bash",
                        r#"{"command":"python3 -c \"assert 1 + 1 == 2; print('VERIFIED')\""}"#,
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(
                    model,
                    "Fresh verification passed.\n```goshcoder-hardening-resolution-v1\n{\"resolvedFindingIds\":[\"F-01\"],\"resolutionEvidence\":\"Fixed NVMe PRP2 alignment and ran fresh verification\"}\n```",
                ),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    sb.write_agent_file(
        "auto.json",
        &serde_json::to_string_pretty(&standard_auto_config(&server.addr, false, false)).unwrap(),
    );

    // Seed workspace state in Hardening with one open blocking finding F-01.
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
            "originalObjective": "Harden GoshDOS NVMe driver",
            "auditFindings": [{
                "id": 1,
                "findingId": "F-01",
                "severity": "critical",
                "summary": "NVMe PRP2 alignment violation",
                "evidence": "kernel/nvme.c:214",
                "blocking": true,
                "resolved": false
            }],
            "activeAudit": {
                "auditId": "audit-1-1",
                "stage": 2,
                "sourceRevision": "ff8fd97",
                "scopeReviewed": ["kernel/nvme.c"],
                "confirmedFindings": [{
                    "findingId": "F-01",
                    "severity": "critical",
                    "summary": "NVMe PRP2 alignment violation",
                    "affectedComponents": ["kernel/nvme.c"],
                    "evidence": "kernel/nvme.c:214",
                    "confirmed": true,
                    "blocking": true,
                    "resolved": false
                }],
                "requiresHardening": true,
                "status": "completed-with-confirmed-findings",
                "submittedVia": "tool",
                "advisorReviewCompleted": true
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Step 0: Attempt to declare hardening complete while F-01 is still open -> REJECTED!
    // In 2.3.3, an incomplete hardening phase with a stagnant executor explicitly pauses
    // (never silently exiting 0 into an idle Ready state and never leaving hardening).
    let (ok0, _o0, e0) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/wonder-hardening",
            "Continue hardening",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(
        !ok0,
        "step 0 should pause explicitly while F-01 is open: {e0}"
    );
    let st0 = sb.read_auto_state();
    assert_eq!(st0["phase"].as_str(), Some("paused"));
    assert_eq!(st0["prePausePhase"].as_str(), Some("hardening"));
    assert_eq!(
        st0["activeProfile"].as_str(),
        Some("hardening"),
        "MUST NOT leave Hardening while F-01 is unresolved"
    );

    // Resume hardening before Step 1.
    let (res1_ok, _, res1_err) = sb.run_cli(
        &["auto", "resume"],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(res1_ok, "resume before step 1 failed: {res1_err}");

    // Step 1: Mark F-01 resolved WITHOUT running any verifying check -> STILL blocked from Implementation!
    phase_step.store(1, Ordering::SeqCst);
    let (ok1, _o1, e1) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/wonder-hardening",
            "Mark F-01 resolved",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(
        !ok1,
        "step 1 should pause explicitly while fresh verification check is missing: {e1}"
    );
    let st1 = sb.read_auto_state();
    assert_eq!(st1["phase"].as_str(), Some("paused"));
    assert_eq!(st1["prePausePhase"].as_str(), Some("hardening"));
    assert_eq!(
        st1["activeProfile"].as_str(),
        Some("hardening"),
        "MUST NOT resume feature development before fresh verification check passes"
    );

    // Resume hardening before Step 2.
    let (res2_ok, _, res2_err) = sb.run_cli(
        &["auto", "resume"],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(res2_ok, "resume before step 2 failed: {res2_err}");

    // Step 2: Run fresh passing verifying command -> cleanly returns to Implementation (`sustained`)!
    phase_step.store(2, Ordering::SeqCst);
    let (ok2, _o2, e2) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-tools",
            "-m",
            "omni/wonder-hardening",
            "Run verification tests and finish hardening",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(ok2, "step 2 failed: {e2}");
    let st_final = sb.read_auto_state();
    assert_eq!(st_final["phase"].as_str(), Some("implementation"));
    assert_eq!(st_final["activeProfile"].as_str(), Some("sustained"));
}

/// Matrix Items 33, 34: Initial audit (`ralphEnabled: false`) followed by first
/// Ralph activation on `sustained` (`maxIterations: 100`), AND existing Ralph
/// mission preserved (suspended without losing/bumping iterations or creating
/// duplicate loops) across a periodic audit!
#[test]
fn matrix_ralph_mission_preservation_and_initial_audit_first_ralph_activation() {
    // Part A: Initial audit -> clean -> returns to sustained -> first Ralph activation (100 max iters)!
    let sb = Sandbox::new("ralph-continuity");
    let server = MockServer::start(Arc::new(|path, req| {
        if path.contains("/v1/systemone") {
            if req["questions"].get("situation").is_some() {
                return (
                    200,
                    "application/json".to_owned(),
                    jev_checkpoint(req, "productive_work", 0.95, "continue").to_string(),
                );
            }
            return (
                200,
                "application/json".to_owned(),
                jev_initial_audit(req).to_string(),
            );
        }
        if path.contains("/chat/completions") {
            let model = req["model"].as_str().unwrap_or("");
            if model == "haiku-sum" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(model, &summarizer_reply_json()),
                );
            }
            let all = req["messages"].to_string();
            if all.contains("STAGE 2") || all.contains("Stage 2") {
                let block = json!({
                    "stage": 2,
                    "scopeReviewed": ["kernel/nvme.c"],
                    "completionStatus": "completed-clean",
                    "confirmedFindings": []
                });
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        &format!("Audit clean.\n```goshcoder-audit-result-v1\n{block}\n```"),
                    ),
                );
            }
            if all.contains("Ralph") || model == "ember-sustained" {
                return (
                    200,
                    "text/event-stream".to_owned(),
                    sse_text_reply(
                        model,
                        "Sustained implementation complete. <promise>COMPLETE</promise>",
                    ),
                );
            }
            return (
                200,
                "text/event-stream".to_owned(),
                sse_text_reply(model, "Stage 1 clean."),
            );
        }
        (404, "text/plain".to_owned(), "not found".to_owned())
    }));

    write_mock_omniroute(&sb, &server.addr);
    let mut cfg = standard_auto_config(&server.addr, false, false);
    cfg["profiles"]["sustained"]["ralphEnabled"] = json!(true);
    cfg["profiles"]["sustained"]["ralphMaxIterations"] = json!(100);
    sb.write_agent_file("auto.json", &serde_json::to_string_pretty(&cfg).unwrap());

    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-ralph",
            "-name",
            "goshdos-ralph-mission",
            "-m",
            "omni/ember-sustained",
            "Initial audit followed by sustained 100-iteration mission",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(ok, "initial audit -> ralph activation failed:\n{err}");
    let st = sb.read_auto_state();
    assert_eq!(st["phase"].as_str(), Some("implementation"));
    assert_eq!(st["activeProfile"].as_str(), Some("sustained"));

    // Verify exactly ONE Ralph loop was created with maxIterations = 100!
    let ralph_dir = sb.workspace.join(".ralph");
    let loop_files: Vec<_> = fs::read_dir(&ralph_dir)
        .expect(".ralph dir must exist after entering sustained profile")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(
        loop_files.len(),
        1,
        "must create exactly one Ralph mission loop"
    );
    let loop_json: Value =
        serde_json::from_str(&fs::read_to_string(loop_files[0].path()).unwrap()).unwrap();
    assert_eq!(loop_json["maxIterations"].as_i64(), Some(100));

    // Part B: Now seed that loop as `active` at iteration 4/100, run a periodic audit,
    // and verify it returns to `implementation` with the SAME single loop preserved at
    // iteration 4 (NEVER reset to 1, NEVER duplicated)!
    let mut patched_loop = loop_json.clone();
    patched_loop["status"] = json!("active");
    patched_loop["iteration"] = json!(4);
    fs::write(
        loop_files[0].path(),
        serde_json::to_string_pretty(&patched_loop).unwrap(),
    )
    .unwrap();

    let (ok2, _out2, err2) = sb.run_cli(
        &[
            "run",
            "-auto=full",
            "-ralph",
            "-continue",
            "-m",
            "omni/ember-sustained",
            "Perform periodic independent audit and resume mission",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-matrix-123456"),
            ("TYPESAFE_API_KEY", "ts-matrix-123456"),
        ],
    );
    assert!(ok2, "periodic audit preserving ralph failed:\n{err2}");
    let loop_files_after: Vec<_> = fs::read_dir(&ralph_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(
        loop_files_after.len(),
        1,
        "periodic audit MUST NOT create a competing Ralph loop"
    );
    let loop_after: Value =
        serde_json::from_str(&fs::read_to_string(loop_files_after[0].path()).unwrap()).unwrap();
    assert_eq!(
        loop_after["iteration"].as_i64(),
        Some(4),
        "Ralph iteration count MUST be preserved exactly at 4 across audit (not reset to 1 or bumped to 5)"
    );
    assert_eq!(loop_after["maxIterations"].as_i64(), Some(100));
}

/// Matrix Items 16, 36, 38, 39, 40 + Section 15 (2.3.1 Session Recovery):
/// - Restart during `independent-audit-stage-2 -> hardening` transition journal
///   recovers safely without losing findings.
/// - Authentic 2.3.1 GoshDOS state file (`audit-complete` at 17% -> `implementation`)
///   is detected automatically, recovered via `goshcoder auto audit recover`
///   without inventing findings, and transitioned to `Hardening` via
///   `goshcoder auto audit submit <file.json>`.
/// - CLI `goshcoder auto profiles add` enforces Muse `max`, independent role
///   thinking levels, unsupported effort rejection, and unknown flag rejection!
#[test]
fn matrix_restart_recovery_231_session_migration_and_cli_thinking_validation() {
    let sb = Sandbox::new("recovery-and-thinking");
    let env = [
        ("OPENAI_API_KEY", "sk-openai-matrix-123456"),
        ("ANTHROPIC_API_KEY", "sk-ant-matrix-123456"),
        ("META_API_KEY", "meta-matrix-123456"),
        ("TYPESAFE_API_KEY", "ts-matrix-123456"),
    ];

    // 1. CLI thinking validation (Items 38, 39, 40):
    let (ok_muse, out_muse, err_muse) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "sustained",
            "muse-code/muse-ember-1.1",
            "--role",
            "sustained",
            "--thinking",
            "max",
            "--advisor",
            "claude-code/opus",
            "--advisor-thinking",
            "high",
            "--arbitrator",
            "muse-code/muse-wonder-full-1.0",
            "--arbitrator-thinking",
            "max",
            "--allow-arbitrator-substitute",
            "--ralph",
            "--ralph-max",
            "100",
            "--ralph-reflect",
            "5",
        ],
        &env,
    );
    assert!(ok_muse, "valid Muse max profile add failed: {err_muse}");
    assert!(
        out_muse.contains("muse-code/muse-ember-1.1 [max]"),
        "{out_muse}"
    );
    assert!(out_muse.contains("claude-code/opus [high]"), "{out_muse}");
    assert!(
        out_muse.contains("muse-code/muse-wonder-full-1.0 [max]"),
        "{out_muse}"
    );
    assert!(out_muse.contains("substitute-opt-in"), "{out_muse}");

    // Add audit & hardening profiles too for recovery below.
    let (ok_aud, _, err_aud) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "audit",
            "muse-code/muse-wonder-full-1.0",
            "--role",
            "audit",
            "--thinking",
            "max",
        ],
        &env,
    );
    assert!(ok_aud, "audit profile add failed: {err_aud}");
    let (ok_hard, _, err_hard) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "hardening",
            "muse-code/muse-wonder-full-1.0",
            "--role",
            "hardening",
            "--thinking",
            "max",
        ],
        &env,
    );
    assert!(ok_hard, "hardening profile add failed: {err_hard}");

    // Unsupported thinking effort (`muse-spark-1.2` caps at `xhigh`, NOT `max`) -> rejected!
    let (ok_bad_think, _, err_bad_think) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "bad-spark",
            "muse-code/muse-spark-1.2",
            "--thinking",
            "max",
        ],
        &env,
    );
    assert!(!ok_bad_think, "unsupported thinking level MUST fail CLI");
    assert!(err_bad_think.contains("not supported"), "{err_bad_think}");

    // Unknown CLI flag -> rejected!
    let (ok_bad_flag, _, err_bad_flag) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "bad-flag",
            "muse-code/muse-ember-1.1",
            "--bogus-option",
            "value",
        ],
        &env,
    );
    assert!(!ok_bad_flag, "unknown CLI flag MUST fail");
    assert!(err_bad_flag.contains("unknown option"), "{err_bad_flag}");

    // 2. Restart recovery during audit-to-hardening transition (Item 36 + R30-P0-05 + R33-P0-09/11):
    // Point `hardening` at an available provider (`openai/gpt-5.4`, authorized via OPENAI_API_KEY
    // in `env`) and create a valid verified, handover-seeded destination session file matching
    // `destinationSessionId` on disk so attached crash recovery can verify its session header,
    // ID, and effective handover seed before promoting `hardening`!
    let (ok_hard_avail, _, err_hard_avail) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "hardening",
            "openai/gpt-5.4",
            "--role",
            "hardening",
            "--thinking",
            "high",
        ],
        &env,
    );
    assert!(
        ok_hard_avail,
        "updating hardening profile to available openai/gpt-5.4 failed: {err_hard_avail}"
    );
    let dest_session_path = sb.agent_dir.join("sessions").join("sess-harden-2.jsonl");
    fs::create_dir_all(dest_session_path.parent().unwrap()).unwrap();
    fs::write(
        &dest_session_path,
        concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"sess-harden-2\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\".\"}\n",
            "{\"type\":\"model_change\",\"id\":\"mc-1\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"provider\":\"openai\",\"modelId\":\"gpt-5.4\"}\n",
            "{\"type\":\"thinking_level_change\",\"id\":\"tc-1\",\"parentId\":\"mc-1\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"thinkingLevel\":\"high\"}\n",
            "{\"type\":\"message\",\"id\":\"seed-1\",\"parentId\":\"tc-1\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"message\":{\"role\":\"user\",\"content\":\"Hardening handover for GoshDOS F-01\",\"timestamp\":1767225601000}}\n"
        ),
    )
    .unwrap();
    let state_path = sb.auto_state_path();
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let canonical_audit = json!({
        "auditId": "audit-7-2",
        "stage": 2,
        "sourceRevision": "",
        "status": "completed-with-confirmed-findings",
        "requiresHardening": true,
        "scopeReviewed": ["kernel/nvme.c"],
        "confirmedFindings": [],
        "suspectedFindings": [],
        "roadmapRecommendations": [],
        "requiredCorrectiveWork": [],
        "verificationRequirements": [],
    });
    let audit_hash: String = Sha256::digest(serde_json::to_vec(&canonical_audit).unwrap())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 7,
            "phase": "independent-audit-stage-2",
            "activeProfile": "audit",
            "originalObjective": "Harden GoshDOS",
            "activeAudit": {
                "auditId": "audit-7-2",
                "stage": 2,
                "status": "completed-with-confirmed-findings",
                "revisionNumber": 1,
                "contentHash": audit_hash,
                "submittedVia": "submit_audit_result",
                "requiresHardening": true,
                "scopeReviewed": ["kernel/nvme.c"]
            },
            "auditFindings": [{
                "id": 1,
                "findingId": "F-01",
                "severity": "critical",
                "summary": "NVMe PRP2 alignment violation",
                "evidence": "kernel/nvme.c:214",
                "blocking": true,
                "resolved": false
            }],
            "inFlightTx": {
                "txId": "tx-audit-harden-crash",
                "startedAtMs": 2000,
                "stage": "destination-initialized",
                "fromPhase": "independent-audit-stage-2",
                "toPhase": "hardening",
                "fromProfile": "audit",
                "toProfile": "hardening",
                "contextStrategy": "fresh_session",
                "sourceSessionId": "sess-audit-1",
                "destinationSessionId": "sess-harden-2",
                "destinationSessionPath": dest_session_path.to_string_lossy(),
                "recoveryCommitSpec": {
                    "fromTaskId": 7,
                    "expectedPauseGeneration": 0,
                    "expectedAuditExit": {
                        "policyVersion": 2,
                        "auditId": "audit-7-2",
                        "stage": 2,
                        "revisionNumber": 1,
                        "status": "completed-with-confirmed-findings",
                        "contentHash": audit_hash,
                        "hasBlockingFindings": false,
                        "requiresHardening": true,
                        "requireAdvisorApproval": false
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // R22-P1-05: External `auto status` is strictly read-only and MUST NOT mutate disk state!
    let (ok_ro_tx, _, err_ro_tx) = sb.run_cli(&["auto", "status"], &env);
    assert!(ok_ro_tx, "read-only auto status failed: {err_ro_tx}");
    let st_after_ro = sb.read_auto_state();
    assert!(
        !st_after_ro["inFlightTx"].is_null(),
        "R22-P1-05: read-only `auto status` MUST NOT mutate disk state!"
    );
    // R33-P0-11: Unattached CLI utility (`auto history`) MUST NOT silently promote a
    // session-bound `DestinationInitialized` transaction without attaching to the destination!
    let (ok_hist_tx, _, err_hist_tx) = sb.run_cli(&["auto", "history"], &env);
    assert!(ok_hist_tx, "unattached auto history failed: {err_hist_tx}");
    let st_after_hist = sb.read_auto_state();
    assert!(
        !st_after_hist["inFlightTx"].is_null(),
        "R33-P0-11: unattached `auto history` MUST retain DestinationInitialized for attached session recovery!"
    );
    // Attached session startup (`chat -fullscreen=false -tools=false -session <dest>`) verifies
    // the destination file + handover seed and promotes deterministically to `hardening`!
    let dest_session_str = dest_session_path.to_string_lossy().into_owned();
    let (ok_rec_tx, _, err_rec_tx) = sb.run_cli(
        &[
            "chat",
            "-fullscreen=false",
            "-tools=false",
            "-session",
            &dest_session_str,
        ],
        &env,
    );
    assert!(
        ok_rec_tx,
        "attached session tx crash recovery startup failed: {err_rec_tx}"
    );
    let st_after_tx = sb.read_auto_state();
    assert_eq!(
        st_after_tx["phase"].as_str(),
        Some("hardening"),
        "unexpected recovered state: {st_after_tx}"
    );
    assert_eq!(st_after_tx["activeProfile"].as_str(), Some("hardening"));
    assert!(st_after_tx["inFlightTx"].is_null());
    assert_eq!(
        st_after_tx["auditFindings"].as_array().map(Vec::len),
        Some(1),
        "confirmed findings MUST survive crash during audit-to-hardening transition"
    );

    // 3. Authentic 2.3.1 GoshDOS session recovery (Section 15):
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "schemaVersion": 1,
            "taskId": 1,
            "phase": "implementation",
            "activeProfile": "sustained",
            "previousProfile": "audit",
            "originalObjective": "GoshDOS full audit, hardening, verification, and Rust path",
            "decisionsInTask": 2,
            "budgets": {
                "decision": {"calls": 2, "spendUsd": 0.3490}
            },
            "history": [
                {
                    "id": 1,
                    "timestampMs": 1000,
                    "trigger": "initial-task",
                    "category": "independent_audit",
                    "complexity": 5,
                    "risk": "high",
                    "selectedProfile": "audit",
                    "confidence": 0.85,
                    "policyOutcome": "accepted",
                    "fromPhase": "idle",
                    "toPhase": "independent-audit-stage-1",
                    "fromProfile": "",
                    "toProfile": "audit",
                    "contextStrategy": "fresh_session",
                    "succeeded": true,
                    "rationale": "initial classification"
                },
                {
                    "id": 2,
                    "timestampMs": 2000,
                    "trigger": "audit-complete",
                    "category": "independent_audit",
                    "complexity": 5,
                    "risk": "high",
                    "selectedProfile": "sustained",
                    "confidence": 0.17,
                    "policyOutcome": "accepted",
                    "fromPhase": "independent-audit-stage-2",
                    "toPhase": "implementation",
                    "fromProfile": "audit",
                    "toProfile": "sustained",
                    "contextStrategy": "continue",
                    "succeeded": true,
                    "rationale": "audit clean; returning to sustained development profile"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // Startup status MUST detect the inconsistent 2.3.1 audit transition!
    let (ok_st, out_st, err_st) = sb.run_cli(&["auto", "status"], &env);
    assert!(ok_st, "auto status on 2.3.1 state failed: {err_st}");
    assert!(
        out_st.contains("Audit recovery warning") || out_st.contains("2.3.1"),
        "must detect inconsistent 2.3.1 audit transition:\n{out_st}"
    );

    // `goshcoder auto audit recover` restores Independent Audit Stage 2 without inventing findings!
    let (ok_rec, out_rec, err_rec) = sb.run_cli(&["auto", "audit", "recover"], &env);
    assert!(ok_rec, "auto audit recover failed: {err_rec}");
    assert!(out_rec.contains("Independent Audit Stage 2"), "{out_rec}");
    let st_rec = sb.read_auto_state();
    assert_eq!(st_rec["phase"].as_str(), Some("independent-audit-stage-2"));
    assert_eq!(st_rec["activeProfile"].as_str(), Some("audit"));
    assert_eq!(st_rec["paused"], json!(true));
    assert_eq!(
        st_rec["decisionsInTask"].as_u64(),
        Some(2),
        "budgets/counters preserved"
    );
    assert_eq!(
        st_rec["auditFindings"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0,
        "recovery MUST NOT invent findings"
    );

    // `goshcoder auto audit submit <file.json>` registers the validated GoshDOS findings & enters Hardening!
    let audit_file = sb.root.join("goshdos_audit_result.json");
    fs::write(
        &audit_file,
        serde_json::to_string_pretty(&goshdos_structured_payload()).unwrap(),
    )
    .unwrap();
    // Move phase back to implementation briefly to also verify direct submit from 2.3.1 state -> Hardening!
    let (ok_sub, out_sub, err_sub) = sb.run_cli(
        &["auto", "audit", "submit", audit_file.to_str().unwrap()],
        &env,
    );
    assert!(ok_sub, "auto audit submit failed: {err_sub}");
    assert!(
        out_sub.contains("completed-with-confirmed-findings"),
        "{out_sub}"
    );
    let st_sub = sb.read_auto_state();
    assert_eq!(st_sub["auditFindings"].as_array().map(Vec::len), Some(4));
    assert_eq!(
        st_sub["activeAudit"]["status"].as_str(),
        Some("completed-with-confirmed-findings")
    );
}
