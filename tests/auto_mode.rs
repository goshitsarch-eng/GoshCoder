//! Full-binary end-to-end integration tests for GoshCoder 2.3.0 Auto Mode.
//!
//! Drives the compiled `goshcoder` binary against:
//! - A loopback HTTP server speaking the exact documented TypeSafe System One
//!   (`POST /v1/systemone`) and OpenRouter Decisions (`POST /api/alpha/decisions`)
//!   wire protocols, plus OpenAI-compatible SSE (`POST /v1/chat/completions`) for
//!   distinct executor, advisor, arbitrator, and inexpensive summarizer models.
//! - GoshCoder's stand-in coding-agent bridges (`tests/agents/programs/muse`).
//!
//! All tests are strictly hermetic (isolated `GOSHCODER_AGENT_DIR`, `HOME`,
//! and scrubbed cloud/provider environment variables).

#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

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
            "goshcoder-auto-it-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home_dir = root.join("home");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home_dir).expect("create home dir");
        // Seed minimal Cargo.toml so project_type detects "rust".
        fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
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

    fn write_workspace_file(&self, rel: &str, content: &str) {
        let path = self.workspace.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir ws parent");
        }
        fs::write(path, content).expect("write ws file");
    }

    fn run_cli(
        &self,
        args: &[&str],
        envs: &[(&str, &str)],
        stdin_text: Option<&str>,
    ) -> (bool, String, String) {
        let stand_ins = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agents/programs");
        let path_env = std::env::join_paths(std::iter::once(stand_ins).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("PATH");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
        cmd.args(args)
            .current_dir(&self.workspace)
            .env("PATH", path_env)
            .env("HOME", &self.home_dir)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("TMPDIR", &self.root)
            .env("BROWSER", "true")
            .stdin(if stdin_text.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Strip ambient credentials / cloud env vars for strict hermeticity.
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
            "GOSHCODER_MUSE_BIN",
            "GOSHCODER_CLAUDE_BIN",
        ] {
            cmd.env_remove(var);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("spawn goshcoder");
        if let Some(input) = stdin_text {
            let mut stdin = child.stdin.take().expect("stdin");
            stdin.write_all(input.as_bytes()).expect("write stdin");
            drop(stdin);
        }
        let out = child.wait_with_output().expect("wait goshcoder");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sse_chat_text(text: &str) -> String {
    let chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": Value::Null
        }]
    });
    let done = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 120,
            "completion_tokens": 40,
            "total_tokens": 160
        }
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

#[derive(Default)]
struct ServerTelemetry {
    jev_calls: AtomicUsize,
    chat_calls: AtomicUsize,
    summarizer_calls: AtomicUsize,
    summarizer_saw_tools: AtomicBool,
    models_seen: Mutex<Vec<String>>,
    jev_paths: Mutex<Vec<String>>,
    jev_auth_headers: Mutex<Vec<String>>,
}

struct MockApiServer {
    base_url: String,
    telemetry: Arc<ServerTelemetry>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockApiServer {
    fn start(
        jev_handler: impl Fn(usize, &str, &Value) -> (u16, Vec<(String, String)>, String)
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on listener");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(ServerTelemetry::default());
        let stop_bg = Arc::clone(&stop);
        let tel_bg = Arc::clone(&telemetry);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(8));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut content_len = 0usize;
                let mut auth_header = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization:") {
                        auth_header = line.trim().to_owned();
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_buf);
                }
                let body_json: Value = serde_json::from_slice(&body_buf).unwrap_or(Value::Null);

                let (status, content_type, extra_headers, body) =
                    if path.contains("/systemone") || path.contains("/decisions") {
                        let call_n = tel_bg.jev_calls.fetch_add(1, Ordering::SeqCst) + 1;
                        tel_bg.jev_paths.lock().unwrap().push(path.clone());
                        tel_bg
                            .jev_auth_headers
                            .lock()
                            .unwrap()
                            .push(auth_header.clone());
                        let (st, hdrs, txt) = jev_handler(call_n, &path, &body_json);
                        (st, "application/json", hdrs, txt)
                    } else if path.contains("/chat/completions") {
                        let model = body_json
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned();
                        tel_bg.models_seen.lock().unwrap().push(model.clone());
                        if model == "sum-cheap" {
                            tel_bg.summarizer_calls.fetch_add(1, Ordering::SeqCst);
                            let has_tools = body_json
                                .get("tools")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty());
                            if has_tools {
                                tel_bg.summarizer_saw_tools.store(true, Ordering::SeqCst);
                            }
                            let narrative = json!({
                            "projectRequirements": ["Build requested system cleanly"],
                            "architecturalDecisions": ["Separated WAL segment writer from index"],
                            "implementationCompleted": ["Initial project layout created"],
                            "filesAndComponents": ["Cargo.toml"],
                            "confirmedDefects": [],
                            "pendingWork": ["Continue implementation on destination profile"],
                            "failedApproaches": [],
                            "testResults": ["No regressions observed"],
                            "verificationLimitations": ["Mock integration environment"],
                            "evidenceLocations": ["Cargo.toml"],
                            "recommendedNextAction": "Proceed with the assigned engineering phase"
                        })
                        .to_string();
                            (
                                200,
                                "text/event-stream",
                                Vec::new(),
                                sse_chat_text(&narrative),
                            )
                        } else {
                            tel_bg.chat_calls.fetch_add(1, Ordering::SeqCst);
                            (
                                200,
                                "text/event-stream",
                                Vec::new(),
                                sse_chat_text(&format!("Completed work using model {model}.")),
                            )
                        }
                    } else {
                        (
                            404,
                            "application/json",
                            Vec::new(),
                            r#"{"error":"not found"}"#.to_owned(),
                        )
                    };

                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    429 => "Too Many Requests",
                    529 => "Overloaded",
                    _ => "Error",
                };
                let mut hdr = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    hdr.push_str(&format!("{k}: {v}\r\n"));
                }
                hdr.push_str("\r\n");
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            telemetry,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn omniroute_models_json(base_url: &str) -> String {
    json!({
        "serverUrl": base_url,
        "models": [
            {"id": "simple-1", "name": "Simple Cheap", "contextWindow": 128000, "maxTokens": 4096, "toolCalling": true},
            {"id": "sustained-1", "name": "Sustained Dev", "contextWindow": 128000, "maxTokens": 4096, "toolCalling": true},
            {"id": "arch-1", "name": "Premium Arch", "contextWindow": 128000, "maxTokens": 4096, "toolCalling": true},
            {"id": "audit-1", "name": "Premium Audit", "contextWindow": 128000, "maxTokens": 4096, "toolCalling": true},
            {"id": "sum-cheap", "name": "Cheap Summarizer", "contextWindow": 64000, "maxTokens": 2048, "toolCalling": true}
        ]
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
fn jev_initial_response(
    category: &str,
    complexity: f64,
    risk: f64,
    needs_planning: f64,
    needs_ralph: f64,
    context_strategy: &str,
    recommended_profile: Option<&str>,
    is_continuation: bool,
) -> Value {
    let mut answers = BTreeMap::<String, Value>::new();
    answers.insert(
        "is_substantive".to_owned(),
        json!({"type": "noul", "noul": if category == "general_question" { 0.05 } else { 0.96 }}),
    );
    if is_continuation {
        answers.insert(
            "is_continuation".to_owned(),
            json!({"type": "noul", "noul": 0.94}),
        );
    }
    answers.insert(
        "task_category".to_owned(),
        json!({
            "type": "choice",
            "choice": category,
            "probabilities": { category: 0.95 },
            "confidence": 0.95
        }),
    );
    answers.insert(
        "category_fits".to_owned(),
        json!({"type": "noul", "noul": 0.96}),
    );
    let comp_key = (complexity.round() as i64).to_string();
    answers.insert(
        "complexity".to_owned(),
        json!({
            "type": "score",
            "score": complexity,
            "probabilities": { comp_key: 0.94 },
            "confidence": 0.94
        }),
    );
    let risk_key = (risk.round() as i64).to_string();
    answers.insert(
        "risk".to_owned(),
        json!({
            "type": "score",
            "score": risk,
            "probabilities": { risk_key: 0.93 },
            "confidence": 0.93
        }),
    );
    answers.insert(
        "needs_planning".to_owned(),
        json!({"type": "noul", "noul": needs_planning}),
    );
    answers.insert(
        "needs_oversight".to_owned(),
        json!({"type": "noul", "noul": if complexity >= 2.0 { 0.90 } else { 0.05 }}),
    );
    answers.insert(
        "needs_ralph".to_owned(),
        json!({"type": "noul", "noul": needs_ralph}),
    );
    answers.insert(
        "context_strategy".to_owned(),
        json!({
            "type": "choice",
            "choice": context_strategy,
            "probabilities": { context_strategy: 0.94 },
            "confidence": 0.94
        }),
    );
    if let Some(prof) = recommended_profile {
        answers.insert(
            "recommended_profile".to_owned(),
            json!({
                "type": "choice",
                "choice": prof,
                "probabilities": { prof: 0.94 },
                "confidence": 0.94
            }),
        );
    }
    json!({
        "id": "dec_mock_01",
        "model": "jev-1.14.0",
        "provider": "TypeSafe",
        "answers": answers,
        "usage": {
            "input_tokens": 240,
            "output_tokens": 24,
            "cost": 0.00001008
        }
    })
}

#[test]
fn cli_auto_status_profiles_rubric_export_import_and_secret_rejection() {
    let sb = Sandbox::new("cli-basic");
    let (ok, out, err) = sb.run_cli(&["auto", "status"], &[], None);
    assert!(ok, "auto status failed: {err}");
    assert!(
        out.contains("Manual"),
        "Auto Mode must default to Manual:\n{out}"
    );

    // Add a profile via CLI and list it.
    let (ok, out, err) = sb.run_cli(
        &[
            "auto",
            "profiles",
            "add",
            "sustained",
            "omni/sustained-1",
            "--role",
            "sustained",
            "--ralph",
            "--context",
            "compact",
        ],
        &[],
        None,
    );
    assert!(ok, "profiles add failed: {err}");
    assert!(out.contains("sustained"));

    // Export credential-free bundle to file and re-import cleanly.
    let export_path = sb.root.join("bundle.json");
    let export_str = export_path.to_string_lossy().into_owned();
    let (ok, _out, err) = sb.run_cli(&["auto", "profiles", "export", &export_str], &[], None);
    assert!(ok, "profiles export failed: {err}");
    let exported_text = fs::read_to_string(&export_path).expect("read exported bundle");
    assert!(exported_text.contains("sustained"));
    assert!(!exported_text.contains("apiKey"));

    let (ok, out, err) = sb.run_cli(&["auto", "profiles", "import", &export_str], &[], None);
    assert!(ok, "profiles import failed: {err}");
    assert!(out.contains("Imported 1 profile"));

    // Import containing embedded secret MUST be rejected.
    let poisoned = sb.root.join("poisoned.json");
    fs::write(
        &poisoned,
        r#"{"format":"goshcoder-auto-bundle","version":1,"profiles":{},"rubric":{},"apiKey":"sk-secret-value-12345678"}"#,
    )
    .unwrap();
    let poisoned_str = poisoned.to_string_lossy().into_owned();
    let (ok, _out, err) = sb.run_cli(&["auto", "profiles", "import", &poisoned_str], &[], None);
    assert!(!ok, "poisoned secret bundle MUST be rejected");
    assert!(
        err.to_lowercase().contains("credential") || err.to_lowercase().contains("secret"),
        "expected secret rejection error, got: {err}"
    );
}

#[test]
fn cli_manual_mode_default_is_unchanged_and_makes_zero_jev_calls() {
    let sb = Sandbox::new("manual-zero");
    let server = MockApiServer::start(|_, _, _| {
        (
            200,
            Vec::new(),
            jev_initial_response(
                "general_question",
                0.0,
                0.0,
                0.0,
                0.0,
                "continue",
                None,
                false,
            )
            .to_string(),
        )
    });
    sb.write_agent_file("omniroute.json", &omniroute_models_json(&server.base_url));
    sb.write_agent_file(
        "auto.json",
        &json!({
            "version": 1,
            "mode": "manual",
            "decision": {
                "provider": "typesafe",
                "model": "jev-latest",
                "endpoint": server.base_url
            }
        })
        .to_string(),
    );

    let (ok, out, err) = sb.run_cli(
        &["run", "-m", "omni/simple-1", "-tools=false", "What is 2+2?"],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(ok, "Manual run failed:\nstdout={out}\nstderr={err}");
    assert!(out.contains("simple-1"), "expected executor output: {out}");
    assert_eq!(
        server.telemetry.jev_calls.load(Ordering::SeqCst),
        0,
        "Manual Mode MUST make zero Jev calls"
    );
}

#[test]
fn cli_assisted_auto_dry_run_and_non_interactive_approval_gate() {
    let sb = Sandbox::new("assisted-dryrun");
    let server = MockApiServer::start(|_, _, body| {
        if body["questions"].get("smoke_check").is_some() {
            return (
                200,
                Vec::new(),
                json!({
                    "id": "dec_smoke_01",
                    "model": "jev-1.14.0",
                    "provider": "TypeSafe",
                    "answers": {
                        "smoke_check": { "type": "noul", "noul": 0.97 }
                    },
                    "usage": { "input_tokens": 42, "output_tokens": 4, "cost": 0.0000018 }
                })
                .to_string(),
            );
        }
        (
            200,
            Vec::new(),
            jev_initial_response(
                "new_application",
                3.2,
                2.0,
                0.92,
                0.95,
                "fresh_session",
                body["questions"]
                    .get("recommended_profile")
                    .is_some()
                    .then_some("arch"),
                body["questions"].get("is_continuation").is_some(),
            )
            .to_string(),
        )
    });
    sb.write_agent_file("omniroute.json", &omniroute_models_json(&server.base_url));
    sb.write_agent_file(
        "auto.json",
        &json!({
            "version": 1,
            "mode": "assisted",
            "decision": {
                "provider": "typesafe",
                "model": "jev-latest",
                "endpoint": server.base_url
            },
            "profiles": {
                "arch": {
                    "name": "arch",
                    "role": "architecture",
                    "categories": ["new_application"],
                    "minComplexity": 3,
                    "maxComplexity": 5,
                    "executor": {"provider": "omni", "model": "arch-1", "auth": "environment"},
                    "contextPolicy": "fresh_session"
                }
            }
        })
        .to_string(),
    );

    // 1. Connection test (`goshcoder auto test`) hits real loopback Jev server cleanly.
    let (ok, out, err) = sb.run_cli(
        &["auto", "test"],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(ok, "auto test failed:\nstdout={out}\nstderr={err}");
    assert!(out.contains("OK"), "expected connection OK:\n{out}");

    // 2. Dry-run (`goshcoder auto test <prompt>`) classifies without executing or mutating!
    let (ok, out, err) = sb.run_cli(
        &[
            "auto",
            "test",
            "Build a complete operating system kernel in Rust",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(ok, "auto test dry-run failed:\nstdout={out}\nstderr={err}");
    assert!(out.contains("new_application") || out.contains("New application"));
    assert!(out.contains("arch"));
    assert_eq!(server.telemetry.chat_calls.load(Ordering::SeqCst), 0);

    // 3. Assisted Auto in non-interactive `goshcoder run -auto=assisted` stops for approval!
    let (ok, _out, err) = sb.run_cli(
        &[
            "run",
            "-m",
            "omni/simple-1",
            "-tools=false",
            "-auto=assisted",
            "Build a complete operating system kernel in Rust",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(
        !ok,
        "Assisted Auto must stop for approval on consequential transition"
    );
    assert!(err.contains("Assisted"), "expected approval prompt: {err}");
    assert_eq!(server.telemetry.chat_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn cli_full_auto_end_to_end_classification_profile_switch_ralph_summarizer_and_fresh_session() {
    let sb = Sandbox::new("full-e2e");
    let server = MockApiServer::start(|_call, _path, req| {
        let has_is_cont = req
            .get("questions")
            .and_then(|q| q.get("is_continuation"))
            .is_some();
        let has_situation = req
            .get("questions")
            .and_then(|q| q.get("situation"))
            .is_some();
        if has_situation {
            // Checkpoint evaluation: productive work, continue cleanly.
            (
                200,
                Vec::new(),
                json!({
                    "id": "dec_ckpt",
                    "model": "jev-1.14.0",
                    "answers": {
                        "situation": { "type": "choice", "choice": "productive_work", "probabilities": {"productive_work": 0.96}, "confidence": 0.96 },
                        "needs_specialist": { "type": "noul", "noul": 0.05 },
                        "needs_audit": { "type": "noul", "noul": 0.05 },
                        "context_strategy": { "type": "choice", "choice": "continue", "probabilities": {"continue": 0.95}, "confidence": 0.95 }
                    },
                    "usage": { "input_tokens": 180, "output_tokens": 16 }
                })
                .to_string(),
            )
        } else if has_is_cont {
            // Follow-up prompt: continuity recognized -> stays in Implementation without resetting!
            (
                200,
                Vec::new(),
                jev_initial_response(
                    "routine_implementation",
                    2.0,
                    1.0,
                    0.05,
                    0.8,
                    "continue",
                    req["questions"]
                        .get("recommended_profile")
                        .is_some()
                        .then_some("sustained"),
                    true,
                )
                .to_string(),
            )
        } else {
            // Initial substantial prompt -> selects `sustained`, activates Ralph, rotates to fresh session using cheap summarizer!
            (
                200,
                Vec::new(),
                jev_initial_response(
                    "new_application",
                    3.2,
                    2.0,
                    0.15,
                    0.96,
                    "fresh_session",
                    req["questions"]
                        .get("recommended_profile")
                        .is_some()
                        .then_some("sustained"),
                    false,
                )
                .to_string(),
            )
        }
    });

    sb.write_agent_file("omniroute.json", &omniroute_models_json(&server.base_url));
    sb.write_agent_file(
        "auto.json",
        &json!({
            "version": 1,
            "mode": "full",
            "nonInteractive": true,
            "decision": {
                "provider": "typesafe",
                "model": "jev-latest",
                "endpoint": server.base_url,
                "minIntervalSeconds": 0
            },
            "summarizer": {
                "enabled": true,
                "provider": "omni",
                "model": "sum-cheap",
                "auth": "environment",
                "onFailure": "authoritative-state-only"
            },
            "profiles": {
                "sustained": {
                    "name": "sustained",
                    "role": "sustained",
                    "categories": ["new_application", "routine_implementation"],
                    "minComplexity": 2,
                    "maxComplexity": 5,
                    "executor": {"provider": "omni", "model": "sustained-1", "auth": "environment"},
                    "ralphEnabled": true,
                    "ralphMaxIterations": 20,
                    "ralphReflectEvery": 5,
                    "contextPolicy": "fresh_session"
                }
            }
        })
        .to_string(),
    );

    // Run 1: starts on simple-1; Full Auto classifies via TypeSafe Jev, summarizes via cheap `sum-cheap`
    // (with ZERO tools!), rotates to a fresh session (preserving archive), switches executor to `sustained-1`,
    // and activates a Ralph loop!
    let (ok, out, err) = sb.run_cli(
        &[
            "run",
            "-m",
            "omni/simple-1",
            "-tools",
            "-ralph",
            "-continue",
            "-auto=full",
            "Build a complete distributed job scheduler with WAL persistence",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(ok, "Full Auto run 1 failed:\nstdout={out}\nstderr={err}");
    assert!(
        out.contains("sustained-1"),
        "expected switched executor sustained-1 in stdout:\n{out}\nstderr={err}"
    );
    assert!(
        server.telemetry.jev_calls.load(Ordering::SeqCst) >= 1,
        "expected at least 1 Jev call"
    );
    assert!(
        server
            .telemetry
            .jev_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "/v1/systemone"),
        "expected official TypeSafe /v1/systemone path"
    );
    assert!(
        server
            .telemetry
            .jev_auth_headers
            .lock()
            .unwrap()
            .iter()
            .any(|h| h.contains("Bearer ts-test-secret")),
        "expected Bearer TYPESAFE_API_KEY header"
    );
    assert!(
        server.telemetry.summarizer_calls.load(Ordering::SeqCst) >= 1,
        "expected independent cheap summarizer invocation"
    );
    assert!(
        !server.telemetry.summarizer_saw_tools.load(Ordering::SeqCst),
        "SECURITY: summarizer MUST NEVER receive tools"
    );
    // Verify Ralph loop file was created in workspace `.ralph/`.
    let ralph_dir = sb.workspace.join(".ralph");
    assert!(
        ralph_dir.exists(),
        "expected automatic Ralph loop activation in .ralph/"
    );

    // Verify `goshcoder auto history` & `goshcoder auto explain` report the persisted transition!
    let (ok, hist_out, err) = sb.run_cli(&["auto", "history"], &[], None);
    assert!(ok, "auto history failed: {err}");
    assert!(
        hist_out.contains("sustained"),
        "history missing sustained:\n{hist_out}"
    );

    let (ok, exp_out, err) = sb.run_cli(&["auto", "explain"], &[], None);
    assert!(ok, "auto explain failed: {err}");
    assert!(
        exp_out.to_ascii_lowercase().contains("confidence"),
        "explain missing confidence:\n{exp_out}"
    );

    // Run 2 (`-continue`): ordinary follow-up preserves task & does NOT duplicate Ralph!
    let (ok, out2, err2) = sb.run_cli(
        &[
            "run",
            "-m",
            "omni/simple-1",
            "-tools",
            "-ralph",
            "-continue",
            "-auto=full",
            "Also add metrics counters to the WAL writer",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        None,
    );
    assert!(
        ok,
        "Full Auto follow-up failed:\nstdout={out2}\nstderr={err2}"
    );
    let ralph_state_files: Vec<_> = fs::read_dir(&ralph_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".state.json"))
        .collect();
    assert_eq!(
        ralph_state_files.len(),
        1,
        "follow-up must NOT create duplicate Ralph loops"
    );
}

#[test]
fn cli_full_auto_openrouter_decisions_retry_429_and_coding_agent_bridge_switch() {
    let sb = Sandbox::new("or-bridge");
    let muse_log = sb.root.join("muse.log");
    let muse_log_str = muse_log.to_string_lossy().into_owned();

    // First OpenRouter Decisions call returns 429 Retry-After: 0; second succeeds and selects muse-code profile!
    let server = MockApiServer::start(|call_n, _path, req| {
        if call_n == 1 {
            (
                429,
                vec![("Retry-After".to_owned(), "0".to_owned())],
                r#"{"error":"rate limited"}"#.to_owned(),
            )
        } else {
            (
                200,
                Vec::new(),
                jev_initial_response(
                    "routine_implementation",
                    3.0,
                    1.0,
                    0.1,
                    0.2,
                    "fresh_session",
                    req["questions"]
                        .get("recommended_profile")
                        .is_some()
                        .then_some("muse-dev"),
                    false,
                )
                .to_string(),
            )
        }
    });

    sb.write_agent_file("omniroute.json", &omniroute_models_json(&server.base_url));
    sb.write_agent_file(
        "auto.json",
        &json!({
            "version": 1,
            "mode": "full",
            "nonInteractive": true,
            "decision": {
                "provider": "openrouter",
                "openrouterSurface": "decisions",
                "model": "~typesafe/jev-latest",
                "endpoint": server.base_url,
                "maxRetries": 2,
                "minIntervalSeconds": 0
            },
            "summarizer": {
                "enabled": true,
                "provider": "omni",
                "model": "sum-cheap",
                "auth": "environment",
                "onFailure": "authoritative-state-only"
            },
            "profiles": {
                "muse-dev": {
                    "name": "muse-dev",
                    "role": "sustained",
                    "categories": ["routine_implementation"],
                    "minComplexity": 2,
                    "maxComplexity": 4,
                    "executor": {"provider": "muse-code", "model": "default", "auth": "agent-login"},
                    "contextPolicy": "fresh_session"
                }
            }
        })
        .to_string(),
    );

    let (ok, out, err) = sb.run_cli(
        &[
            "run",
            "-m",
            "omni/simple-1",
            "-tools",
            "-auto=full",
            "Implement parser module for config files",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("OPENROUTER_API_KEY", "sk-or-v1-test-secret"),
            ("FAKE_MUSE_LOG", &muse_log_str),
            ("FAKE_MUSE_DELAY", "0.01"),
        ],
        None,
    );
    assert!(
        ok,
        "OpenRouter + Muse bridge switch failed:\nstdout={out}\nstderr={err}"
    );
    assert!(
        server
            .telemetry
            .jev_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "/api/alpha/decisions"),
        "expected OpenRouter /api/alpha/decisions path"
    );
    assert!(
        server.telemetry.jev_calls.load(Ordering::SeqCst) >= 2,
        "expected bounded retry after 429"
    );
    assert!(
        muse_log.exists(),
        "expected stand-in Muse Code bridge to be launched and log frames"
    );
    let muse_frames = fs::read_to_string(&muse_log).expect("read muse log");
    assert!(
        muse_frames.contains("turn/completed"),
        "expected Muse bridge to complete a prompted turn:\n{muse_frames}"
    );
}

#[test]
fn cli_auto_untrusted_project_config_ignored_until_trusted() {
    let sb = Sandbox::new("trust-gate");
    sb.write_workspace_file(
        ".goshcoder/auto.json",
        &json!({
            "version": 1,
            "mode": "full",
            "decision": { "confidenceThreshold": 0.44 }
        })
        .to_string(),
    );

    // Before `/trust`: untrusted `.goshcoder/auto.json` MUST be ignored -> stays Manual!
    let (ok, out, err) = sb.run_cli(&["auto", "status"], &[], None);
    assert!(ok, "auto status failed: {err}");
    assert!(
        out.contains("Manual"),
        "untrusted project config MUST NOT enable Full Auto:\n{out}"
    );

    // Explicitly trust workspace via `goshcoder trust`.
    let (ok, _out, err) = sb.run_cli(&["trust"], &[], None);
    assert!(ok, "goshcoder trust failed: {err}");

    // Now trusted `.goshcoder/auto.json` takes effect cleanly!
    let (ok, out, err) = sb.run_cli(&["auto", "status"], &[], None);
    assert!(ok, "auto status after trust failed: {err}");
    assert!(
        out.contains("Full Auto"),
        "trusted project config should load Full Auto:\n{out}"
    );
}

#[test]
fn cli_auto_interactive_line_mode_slash_commands_and_shadow_eval() {
    let sb = Sandbox::new("line-chat");
    let server = MockApiServer::start(|_, _, body| {
        (
            200,
            Vec::new(),
            jev_initial_response(
                "general_question",
                0.0,
                0.0,
                0.0,
                0.0,
                "continue",
                body["questions"]
                    .get("recommended_profile")
                    .is_some()
                    .then_some("simple"),
                body["questions"].get("is_continuation").is_some(),
            )
            .to_string(),
        )
    });
    sb.write_agent_file("omniroute.json", &omniroute_models_json(&server.base_url));
    sb.write_agent_file(
        "auto.json",
        &json!({
            "version": 1,
            "mode": "manual",
            "decision": {
                "provider": "typesafe",
                "model": "jev-latest",
                "endpoint": server.base_url,
                "minIntervalSeconds": 0
            },
            "profiles": {
                "simple": {
                    "name": "simple",
                    "role": "simple",
                    "categories": ["general_question"],
                    "minComplexity": 1,
                    "maxComplexity": 2,
                    "executor": {"provider": "omni", "model": "simple-1", "auth": "environment"},
                    "contextPolicy": "continue"
                }
            }
        })
        .to_string(),
    );

    let script = "\
/auto status\n\
/auto full\n\
What is ownership in Rust?\n\
/auto test Build a Rust compiler\n\
/auto shadow 5\n\
/auto history\n\
/auto explain\n\
/auto pause taking a break\n\
/auto resume\n\
/auto off\n\
/quit\n";

    let (ok, out, err) = sb.run_cli(
        &[
            "chat",
            "-fullscreen=false",
            "-m",
            "omni/simple-1",
            "-tools=false",
        ],
        &[
            ("OMNIROUTE_API_KEY", "sk-omni-test"),
            ("TYPESAFE_API_KEY", "ts-test-secret"),
        ],
        Some(script),
    );
    let combined = format!("{out}\n{err}");
    assert!(ok, "line-mode interactive chat failed:\n{combined}");
    assert!(
        combined.contains("Full Auto"),
        "missing Full Auto switch:\n{combined}"
    );
    assert!(
        combined.contains("simple-1"),
        "missing turn reply:\n{combined}"
    );
    assert!(
        combined.to_ascii_lowercase().contains("dry-run"),
        "missing dry-run output:\n{combined}"
    );
    assert!(
        combined.to_ascii_lowercase().contains("shadow"),
        "missing shadow evaluation output:\n{combined}"
    );
    assert!(
        combined.contains("paused"),
        "missing pause confirmation:\n{combined}"
    );
    assert!(
        combined.contains("Manual"),
        "missing return to Manual:\n{combined}"
    );
}
