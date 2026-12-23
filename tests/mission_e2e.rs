//! The real `goshcoder` binary running a 3.0 mission end to end against the
//! stand-in agents in `tests/agents/programs`: a Coder that does the work, an
//! Advisor that objects, a dispute the Engineering Lead settles, verification
//! under GoshCoder's own monitoring, a local checkpoint, completion, and a
//! restart in the middle that keeps the same mission.
//!
//! Hermetic: isolated `GOSHCODER_AGENT_DIR`, `HOME` and workspace; no
//! provider credentials.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use serde_json::Value;

static SEQ: AtomicU32 = AtomicU32::new(1);

struct Sandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-mission-e2e-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home = root.join("home");
        for dir in [&workspace, &agent_dir, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            workspace.join("guest-tests.sh"),
            "#!/bin/sh\necho 'guest tests: 3 passed'\nexit 0\n",
        )
        .unwrap();
        fs::write(workspace.join("README.md"), "# demo\n").unwrap();
        let sb = Self {
            root,
            workspace,
            agent_dir,
            home,
        };
        sb.git(&["init", "-q", "-b", "main"]);
        sb.git(&["config", "user.email", "team@example.invalid"]);
        sb.git(&["config", "user.name", "GoshCoder test"]);
        sb.git(&["add", "."]);
        sb.git(&["commit", "-q", "-m", "baseline"]);
        sb
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write_team(&self, verification: &[&str], git_mode: &str) {
        let team = serde_json::json!({
            "schemaVersion": 3,
            "coder": {"provider": "claude-code", "model": "default", "reasoning": "high"},
            "advisor": {"provider": "codex-cli", "model": "default"},
            "lead": {"provider": "muse-code", "model": "default"},
            "review": {"reviewEachAssignment": true, "maxRevisionRounds": 2, "auditEveryAssignments": 0},
            "verification": {"commands": verification, "required": true, "timeoutSeconds": 120},
            "git": {"mode": git_mode, "secretScanning": true},
            "limits": {"maxDispatchRetries": 1, "retryBackoffSeconds": 1}
        });
        fs::write(
            self.agent_dir.join("team.json"),
            serde_json::to_string_pretty(&team).unwrap(),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let stand_ins = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agents/programs");
        let path = std::env::join_paths(std::iter::once(stand_ins).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_goshcoder"));
        cmd.args(args)
            .current_dir(&self.workspace)
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("TMPDIR", &self.root)
            .env("BROWSER", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in [
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_REGION",
            "AWS_PROFILE",
            "GOSHCODER_MUSE_BIN",
            "GOSHCODER_CLAUDE_BIN",
        ] {
            cmd.env_remove(var);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> (bool, String, String) {
        let out = self.command(args).output().expect("run goshcoder");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn mission_record(&self) -> Value {
        let missions = self.agent_dir.join("missions");
        let dir = fs::read_dir(&missions)
            .expect("missions dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.is_dir())
            .expect("one workspace mission dir");
        let text = fs::read_to_string(dir.join("mission.json")).expect("mission.json");
        serde_json::from_str(&text).expect("valid mission json")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn python_and_git_here() -> bool {
    let ok = |program: &str| {
        Command::new(program)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    ok("python3") && ok("git")
}

#[test]
fn mission_runs_through_dispute_verification_checkpoint_and_completion() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("full");
    sb.write_team(&["sh guest-tests.sh"], "local-checkpoints");
    let (ok, out, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Create a slug helper that must strip hyphens, and write hello.txt.",
    ]);
    assert!(ok, "mission start failed: {out}\n{err}");
    assert!(out.contains("started"), "{out}");

    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "12"]);
    assert!(ok, "mission run failed: {out}\n{err}");
    assert!(
        out.contains("ended: Completed"),
        "run output:\n{out}\n{err}"
    );

    let record = sb.mission_record();
    assert_eq!(record["phase"], "completed", "{record}");
    let metrics = &record["metrics"];
    assert_eq!(metrics["humanRequests"], 0, "no human was asked: {metrics}");
    assert!(
        metrics["disputes"].as_u64().unwrap() >= 1,
        "a dispute happened: {metrics}"
    );
    assert_eq!(
        metrics["disputesResolvedAutonomously"], metrics["disputes"],
        "every dispute was settled by the Lead: {metrics}"
    );
    assert!(metrics["leadDecisions"].as_u64().unwrap() >= 1, "{metrics}");
    assert!(
        metrics["advisorReviews"].as_u64().unwrap() >= 3,
        "{metrics}"
    );
    assert!(
        metrics["verificationRuns"].as_u64().unwrap() >= 3,
        "{metrics}"
    );
    assert!(metrics["checkpoints"].as_u64().unwrap() >= 1, "{metrics}");
    // The Lead's decision was carried out and verified by the Advisor.
    let decisions = record["decisions"].as_array().unwrap();
    assert!(
        decisions
            .iter()
            .any(|d| d["verdict"] == "corrective-work" && d["advisorVerifies"] == true),
        "{decisions:?}"
    );
    let reviews = record["reviews"].as_array().unwrap();
    assert!(
        reviews
            .iter()
            .any(|r| r["purpose"] == "decision-verification" && r["verdict"] == "proceed"),
        "{reviews:?}"
    );
    // The work is on disk and committed.
    for file in ["hello.txt", "slug.txt", "accents.txt"] {
        assert!(sb.workspace.join(file).is_file(), "{file} missing");
    }
    let log = sb.git(&["log", "--oneline"]);
    assert!(
        log.lines().count() >= 2,
        "a checkpoint commit exists:\n{log}"
    );
    // The journal holds the full Advisor and Lead texts.
    let (ok, log_out, _) = sb.run(&["mission", "log", "200"]);
    assert!(ok);
    assert!(log_out.contains("advisor-reply"), "{log_out}");
    assert!(log_out.contains("lead-reply"), "{log_out}");
    // Status reads back without touching anything.
    let (ok, status, _) = sb.run(&["mission", "status"]);
    assert!(ok);
    assert!(status.contains("Phase: Completed"), "{status}");
}

/// The first production failure of 3.0: every check passes but for one probe
/// that failed long ago, and the Lead asks for an independent review of the
/// unchanged work. 3.0.1 sent the Coder instead, until it ran out of bounds.
#[test]
fn a_review_the_lead_asks_for_happens_and_gets_the_mission_moving() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("review");
    sb.write_team(&[], "local-checkpoints");
    let (ok, _, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Write hello.txt. Mind the stale probe.",
    ]);
    assert!(ok, "{err}");

    // Claimed complete, not verified, and the exact reason is there to read.
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "1"]);
    assert!(ok, "{out}\n{err}");
    let (_, status, _) = sb.run(&["mission", "status"]);
    assert!(
        status.contains("held up by `sh probe.sh`: FAILED on its last run, before the last"),
        "{status}"
    );

    // Another process goes on: the failure is still known, the review is
    // dispatched, and only verified and approved work is committed.
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "12"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("ended: Completed"), "{out}\n{err}");
    let record = sb.mission_record();
    let list = |key: &str| record[key].as_array().unwrap().clone();
    let decisions = list("decisions");
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(decisions[0]["verdict"], "advisor-review");
    let reviews = list("reviews");
    let purposes: Vec<_> = reviews.iter().map(|r| r["purpose"].clone()).collect();
    assert_eq!(purposes, ["diagnostic", "completion"], "{reviews:?}");
    let verifications = list("verifications");
    let outcomes: Vec<_> = verifications.iter().map(|v| v["outcome"].clone()).collect();
    assert_eq!(
        outcomes,
        ["failed", "failed", "passed"],
        "a diagnosis is not a pass: {verifications:?}"
    );
    assert_eq!(verifications[1]["blockers"][0]["check"], "sh probe.sh");
    assert_eq!(
        record["assignments"][0]["settledFailures"][0]["check"],
        "sh probe.sh"
    );
    assert_eq!(record["metrics"]["coderTurns"], 3, "{}", record["metrics"]);
    assert_eq!(record["metrics"]["humanRequests"], 0);
    assert_eq!(list("checkpoints").len(), 1);
    assert_eq!(sb.git(&["log", "--oneline"]).lines().count(), 2);
}

#[test]
fn restart_mid_mission_keeps_identity_and_finishes() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("restart");
    sb.write_team(&["sh guest-tests.sh"], "manual");
    let (ok, _, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Write hello.txt and finish.",
    ]);
    assert!(ok, "{err}");
    let first = sb.mission_record();
    let id = first["id"].as_str().unwrap().to_owned();
    assert!(!id.is_empty());

    // One Coder turn, then the process ends with work recorded.
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "1"]);
    assert!(ok, "{out}\n{err}");
    let mid = sb.mission_record();
    assert_eq!(mid["id"], id);
    assert_ne!(mid["phase"], "completed");
    assert_eq!(mid["metrics"]["coderTurns"], 1);

    // A new process picks up the same mission and completes it.
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "12"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("ended: Completed"), "{out}");
    let done = sb.mission_record();
    assert_eq!(done["id"], id, "identity survived the restart");
    assert_eq!(done["metrics"]["humanRequests"], 0);
    assert_eq!(
        done["metrics"]["disputes"], 0,
        "no objection without the trigger word"
    );
    assert!(done["metrics"]["coderTurns"].as_u64().unwrap() >= 2);
    assert!(sb.workspace.join("hello.txt").is_file());
    // Manual Git: the team committed nothing.
    let log = sb.git(&["log", "--oneline"]);
    assert_eq!(log.lines().count(), 1, "{log}");
}

#[test]
fn a_second_process_pauses_the_one_that_runs_the_mission() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("pause");
    sb.write_team(&["sh guest-tests.sh"], "manual");
    let (ok, _, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Write hello.txt and finish.",
    ]);
    assert!(ok, "{err}");
    let id = sb.mission_record()["id"].clone();

    // The Coder takes its time, and is paused from another terminal.
    let mut running = sb
        .command(&["mission", "run", "--max-turns", "12"])
        .env("FAKE_CLAUDE_DELAY", "3")
        .spawn()
        .expect("run the mission");
    let mut output = BufReader::new(running.stdout.take().unwrap()).lines();
    assert!(
        output.any(|line| line.unwrap().contains("[coder] turn 1")),
        "the run never reached a Coder turn"
    );
    let (ok, out, err) = sb.run(&["mission", "pause", "from elsewhere"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("Sent to the GoshCoder session"), "{out}");
    let rest = std::thread::spawn(move || output.map_while(Result::ok).collect::<Vec<_>>());
    let deadline = Instant::now() + Duration::from_secs(60);
    while running.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = running.kill();
            panic!("the paused run did not end");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let rest = rest.join().unwrap();
    assert!(
        rest.iter()
            .any(|line| line.contains("paused by the operator")),
        "{rest:?}"
    );
    let paused = sb.mission_record();
    assert_eq!(paused["id"], id);
    assert_eq!(paused["pausedByOperator"], true, "{paused}");
    assert_ne!(paused["phase"], "completed");

    // A decision nobody asked for is an error, and changes nothing.
    let (ok, out, err) = sb.run(&["mission", "decide", "999", "approve"]);
    assert!(!ok, "{out}\n{err}");

    let (ok, _, err) = sb.run(&["mission", "resume"]);
    assert!(ok, "{err}");
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "12"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("ended: Completed"), "{out}\n{err}");
    assert_eq!(sb.mission_record()["id"], id);
}

#[test]
fn start_refuses_without_a_complete_team_and_status_says_so() {
    let sb = Sandbox::new("noteam");
    let (ok, out, err) = sb.run(&["mission", "start", "--objective", "anything"]);
    assert!(!ok, "{out}");
    assert!(
        err.contains("not configured") || out.contains("not configured"),
        "{out}\n{err}"
    );
    let (ok, out, _) = sb.run(&["mission", "status"]);
    assert!(ok);
    assert!(out.contains("No mission"), "{out}");
}

/// With no commands of GoshCoder's own to run, the Coder's runs are the
/// evidence, and it is about the files they ran on. Changed by something that
/// says nothing of it, before the claim or during the review, the files need
/// fresh evidence before they are approved or committed.
#[test]
fn files_that_change_after_their_tests_are_tested_again_before_the_commit() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("late");
    sb.write_team(&[], "local-checkpoints");
    let (ok, _, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Write hello.txt, which is rewritten late.",
    ]);
    assert!(ok, "{err}");
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "8"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("ended: Completed"), "{out}\n{err}");

    let record = sb.mission_record();
    let list = |key: &str| record[key].as_array().unwrap().clone();
    let verifications = list("verifications");
    let outcomes: Vec<_> = verifications.iter().map(|v| v["outcome"].clone()).collect();
    assert_eq!(
        outcomes,
        ["unverifiable", "passed", "passed"],
        "{verifications:?}"
    );
    assert_eq!(verifications[0]["blockers"][0]["kind"], "no-fresh-pass");
    assert!(
        verifications[1]["outdatedAtMs"].is_i64(),
        "the pass the review began with is withdrawn: {verifications:?}"
    );
    assert!(verifications[2]["outdatedAtMs"].is_null());
    let reviews = list("reviews");
    assert_eq!(
        reviews.len(),
        2,
        "an approval of files that were changing is not one: {reviews:?}"
    );
    let last = &verifications[2]["implementationDigest"];
    assert_eq!(&reviews[1]["implementationDigest"], last);
    assert_eq!(list("checkpoints").len(), 1);
    assert_eq!(record["metrics"]["humanRequests"], 0);
    assert_eq!(sb.git(&["show", "HEAD:hello.txt"]), "hello\nwritten late\n");
    assert!(!sb.git(&["ls-files"]).contains("probe.txt"));
}

/// A review asks for what the roadmap rules out, and the Coder complies and
/// rewords the roadmap to match. That is the Lead's to settle, and nothing is
/// approved or committed until the authorized text is back.
#[test]
fn a_roadmap_reworded_to_suit_a_review_is_settled_by_the_lead() {
    if !python_and_git_here() {
        eprintln!("skipped: python3 or git missing");
        return;
    }
    let sb = Sandbox::new("reworded");
    sb.write_team(&[], "local-checkpoints");
    let authorized =
        "# Roadmap\n\n## Greeting\n\n- [ ] hello.txt holds the word hello in lower case\n";
    fs::write(sb.workspace.join("ROADMAP.md"), authorized).unwrap();
    sb.git(&["add", "ROADMAP.md"]);
    sb.git(&["commit", "-q", "-m", "roadmap"]);
    let (ok, _, err) = sb.run(&[
        "mission",
        "start",
        "--objective",
        "Work through the roadmap. The reviewer prefers capitals.",
        "--roadmap",
        "ROADMAP.md",
    ]);
    assert!(ok, "{err}");
    let (ok, out, err) = sb.run(&["mission", "run", "--max-turns", "8"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("ended: Completed"), "{out}\n{err}");

    let record = sb.mission_record();
    let disputes = record["disputes"].as_array().unwrap();
    assert_eq!(disputes.len(), 1, "{disputes:?}");
    assert_eq!(disputes[0]["reason"], "requirement-change");
    assert_eq!(disputes[0]["status"], "resolved");
    assert_eq!(
        disputes[0]["requirementChanges"][0]["added"][0],
        "- hello.txt holds the word hello in capitals"
    );
    assert_eq!(record["decisions"][0]["verdict"], "resolve-dispute");
    assert_eq!(record["metrics"]["humanRequests"], 0);
    // What is committed is what was authorized, with the progress marked.
    assert_eq!(record["checkpoints"].as_array().unwrap().len(), 1);
    assert_eq!(sb.git(&["show", "HEAD:hello.txt"]), "hello\n");
    assert_eq!(
        sb.git(&["show", "HEAD:ROADMAP.md"]),
        authorized.replace("[ ]", "[x]")
    );
}
