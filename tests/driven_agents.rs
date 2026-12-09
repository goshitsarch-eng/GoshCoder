//! The real `goshcoder` binary driving the stand-in agents in
//! `tests/agents/programs`: every interface end to end, including the helper
//! process that brings Claude Code's permission prompts back.
//!
//! The stand-ins are Python programs, so this runs where `python3` is.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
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

/// Runs `goshcoder run` with `arguments` in a workspace of its own, with the
/// stand-ins first on `PATH`.
fn goshcoder(arguments: &[&str], environment: &[(&str, &str)]) -> Run {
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
    // A run that hangs is a failure, not a stuck suite.
    let started = Instant::now();
    loop {
        match child.try_wait().expect("wait") {
            Some(_) => break,
            None if started.elapsed() > Duration::from_secs(90) => {
                let _ = child.kill();
                panic!("goshcoder {arguments:?} did not finish");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let finished = child.wait_with_output().expect("output");
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&finished.stdout),
        String::from_utf8_lossy(&finished.stderr)
    );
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
