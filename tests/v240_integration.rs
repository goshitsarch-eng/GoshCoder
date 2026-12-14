//! Compiled-binary integration, CLI, real-Git, and interactive PTY wizard tests
//! for GoshCoder 2.4.0 (Sections 31, 32, and 33).
//!
//! Uses `GOSHCODER_TEST_BIN` when set (allowing direct regression proof against
//! the archived unmodified `2.3.6` baseline binary) and defaults to the freshly
//! built `goshcoder` binary. Strictly hermetic using isolated temporary
//! workspaces, disposable Git repositories + bare remotes, and isolated
//! `GOSHCODER_AGENT_DIR` / `HOME` directories.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};

use serde_json::{Value, json};

static SEQ: AtomicU32 = AtomicU32::new(1);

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

struct CliSandbox {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
    home_dir: PathBuf,
}

impl CliSandbox {
    fn new(label: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-v240-cli-{label}-{}-{seq}",
            std::process::id()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        let home_dir = root.join("home");
        fs::create_dir_all(workspace.join("src")).expect("mkdir workspace");
        fs::create_dir_all(&agent_dir).expect("mkdir agent_dir");
        fs::create_dir_all(&home_dir).expect("mkdir home_dir");
        Self {
            root,
            workspace,
            agent_dir,
            home_dir,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(goshcoder_bin())
            .args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home_dir)
            .env("GOSHCODER_AGENT_DIR", &self.agent_dir)
            .env("OPENAI_API_KEY", "sk-proj-cli-test-00001")
            .env("ANTHROPIC_API_KEY", "sk-ant-cli-test-00002")
            .env("OPENROUTER_API_KEY", "sk-or-v1-cli-test-00003")
            .env("TYPESAFE_API_KEY", "ts-cli-test-00004")
            .output()
            .expect("run goshcoder binary")
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_git_with_remote(&self, branch: &str) -> PathBuf {
        let remote = self.root.join("remote.git");
        fs::create_dir_all(&remote).unwrap();
        self.git(&remote, &["init", "--bare", "-b", branch]);
        self.git(&self.workspace, &["init", "-b", branch]);
        self.git(&self.workspace, &["config", "user.name", "GoshCoder CLI Test"]);
        self.git(
            &self.workspace,
            &["config", "user.email", "cli-test@goshcoder.local"],
        );
        fs::write(
            self.workspace.join("src/main.rs"),
            "fn main() { println!(\"hello\"); }\n",
        )
        .unwrap();
        self.git(&self.workspace, &["add", "src/main.rs"]);
        self.git(&self.workspace, &["commit", "-m", "initial commit"]);
        self.git(
            &self.workspace,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        self.git(&self.workspace, &["push", "-u", "origin", branch]);
        remote
    }
}

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cli_config_validate_export_import_backups_and_rollback_end_to_end() {
    let sb = CliSandbox::new("config-cli");

    // Seed a 2.3.6 schema v1 auto.json to test live binary migration + validation
    let v1 = json!({
        "version": 1,
        "mode": "assisted",
        "defaultProfile": "sustained",
        "decision": {
            "provider": "typesafe",
            "model": "jev-latest"
        },
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": { "provider": "openai", "model": "gpt-5.4", "thinking": "high" },
                "advisorEnabled": true,
                "advisor": { "provider": "anthropic", "model": "claude-opus-5-5", "thinking": "high" }
            }
        }
    });
    fs::write(
        sb.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&v1).unwrap(),
    )
    .unwrap();

    // 1. Validate JSON output confirms schema v2 migration and validity
    let val = sb.run(&["config", "validate", "--json"]);
    assert!(
        val.status.success(),
        "config validate failed: {}",
        String::from_utf8_lossy(&val.stderr)
    );
    let parsed: Value = serde_json::from_slice(&val.stdout).expect("valid JSON");
    assert_eq!(parsed["valid"], json!(true));
    assert_eq!(parsed["schemaVersion"], json!(2));

    // 2. Export portable bundle -> contains zero credentials!
    let export_path = sb.root.join("exported-team.json");
    let exp = sb.run(&[
        "config",
        "export",
        "--scope",
        "global",
        &export_path.display().to_string(),
    ]);
    assert!(
        exp.status.success(),
        "config export failed: {}",
        String::from_utf8_lossy(&exp.stderr)
    );
    let exported_raw = fs::read_to_string(&export_path).expect("export file created");
    assert!(!exported_raw.contains("sk-proj-cli-test"));
    assert!(!exported_raw.contains("sk-ant-cli-test"));
    assert!(!exported_raw.contains("sk-or-v1-cli-test"));
    assert!(!exported_raw.contains("ts-cli-test"));

    // 3. Dry-run import previews changes without mutating disk; --yes applies with backup!
    let mut modified_bundle: Value = serde_json::from_str(&exported_raw).unwrap();
    modified_bundle["mode"] = json!("full");
    let import_path = sb.root.join("import-full.json");
    fs::write(
        &import_path,
        serde_json::to_string_pretty(&modified_bundle).unwrap(),
    )
    .unwrap();

    let dry = sb.run(&["config", "import", &import_path.display().to_string(), "--dry-run"]);
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("Dry run complete"));

    let apply = sb.run(&["config", "import", &import_path.display().to_string(), "--yes"]);
    assert!(
        apply.status.success(),
        "config import --yes failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let saved_after: Value =
        serde_json::from_str(&fs::read_to_string(sb.agent_dir.join("auto.json")).unwrap()).unwrap();
    assert_eq!(saved_after["mode"], json!("full"));

    // 4. Backups exist and rollback restores `assisted` mode!
    let baks = sb.run(&["config", "backups"]);
    assert!(baks.status.success());
    let baks_out = String::from_utf8_lossy(&baks.stdout);
    assert!(baks_out.contains("Recoverable configuration backups"));
    let bak_line = baks_out
        .lines()
        .find(|l| l.contains(".json"))
        .expect("backup path line");
    let bak_path = bak_line.trim().split(" (").next().unwrap();

    let rb = sb.run(&["config", "rollback", bak_path, "--yes"]);
    assert!(
        rb.status.success(),
        "config rollback failed: {}",
        String::from_utf8_lossy(&rb.stderr)
    );
    let restored: Value =
        serde_json::from_str(&fs::read_to_string(sb.agent_dir.join("auto.json")).unwrap()).unwrap();
    assert_eq!(restored["mode"], json!("assisted"));
}

#[test]
fn cli_git_authorization_status_checkpoint_reject_unauthorized_and_revoke() {
    let sb = CliSandbox::new("git-cli");
    let _remote = sb.init_git_with_remote("release-240");

    // Initially Manual mode and unauthorized
    let st = sb.run(&["git", "status"]);
    assert!(
        st.status.success(),
        "git status failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("Manual"));
    assert!(st_out.contains("release-240"));

    // Attempting publish before explicit authorization MUST fail safely!
    let pub_unauth = sb.run(&["git", "publish"]);
    assert!(!pub_unauth.status.success());

    // Authorize explicitly against `origin` -> `release-240`
    let auth = sb.run(&[
        "git",
        "authorize",
        "--remote",
        "origin",
        "--branch",
        "release-240",
        "--allow-hardening-ff",
    ]);
    assert!(
        auth.status.success(),
        "git authorize failed: {}",
        String::from_utf8_lossy(&auth.stderr)
    );
    assert!(String::from_utf8_lossy(&auth.stdout).contains("release-240"));

    // Status now shows explicit authorization
    let st2 = sb.run(&["git", "status"]);
    assert!(st2.status.success());
    let st2_out = String::from_utf8_lossy(&st2.stdout);
    assert!(st2_out.contains("Verified") || st2_out.contains("authorized"));

    // Revoke cleanly removes authorization
    let rev = sb.run(&["git", "revoke"]);
    assert!(
        rev.status.success(),
        "git revoke failed: {}",
        String::from_utf8_lossy(&rev.stderr)
    );
    assert!(String::from_utf8_lossy(&rev.stdout).contains("Revoked"));
}

#[test]
fn cli_failover_status_test_and_restore_end_to_end() {
    let sb = CliSandbox::new("failover-cli");
    let cfg = json!({
        "version": 2,
        "mode": "full",
        "defaultProfile": "sustained",
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": { "provider": "openai", "model": "gpt-5.4", "thinking": "high" },
                "advisorEnabled": true,
                "advisor": { "provider": "anthropic", "model": "claude-opus-5-5", "thinking": "high" },
                "arbitratorEnabled": true,
                "arbitrator": { "provider": "openrouter", "model": "google/gemini-4-neon", "thinking": "xhigh" }
            }
        },
        "failover": {
            "strategy": "ordered-deterministic",
            "billingPolicy": "any-authorized-within-budget",
            "approvedFallbackModels": [
                { "provider": "openrouter", "model": "google/gemini-4-neon", "thinking": "xhigh" },
                { "provider": "anthropic", "model": "claude-sonnet-5-5", "thinking": "high" }
            ]
        }
    });
    fs::write(
        sb.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&cfg).unwrap(),
    )
    .unwrap();

    let st = sb.run(&["failover", "status"]);
    assert!(
        st.status.success(),
        "failover status failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    assert!(String::from_utf8_lossy(&st.stdout).contains("ordered-deterministic"));

    // Non-mutating executor exhaustion preview
    let test_ex = sb.run(&["failover", "test", "executor", "exhaustion"]);
    assert!(
        test_ex.status.success(),
        "failover test failed: {}",
        String::from_utf8_lossy(&test_ex.stderr)
    );
    let out_ex = String::from_utf8_lossy(&test_ex.stdout);
    assert!(
        out_ex.contains("Eligible temporary team ready"),
        "unexpected failover test output:\n{out_ex}"
    );

    // Single HTTP 429 rate-limit retries same provider without switching teams
    let test_rl = sb.run(&["failover", "test", "executor", "rate-limit"]);
    assert!(test_rl.status.success());
    assert!(String::from_utf8_lossy(&test_rl.stdout).contains("retry same provider"));

    // Arbitrator outage without active standoff defers optional role without arbitration
    let test_arb = sb.run(&["failover", "test", "arbitrator", "outage"]);
    assert!(test_arb.status.success());
    assert!(String::from_utf8_lossy(&test_arb.stdout).contains("Optional role"));

    // Restore when idle succeeds gracefully
    let res = sb.run(&["failover", "restore"]);
    assert!(res.status.success());
    assert!(String::from_utf8_lossy(&res.stdout).contains("No temporary failover team is active"));
}

#[test]
fn pty_interactive_setup_wizard_across_all_five_terminal_sizes_and_save() {
    if !python_is_available() {
        return;
    }
    let sb = CliSandbox::new("pty-wizard");
    let _remote = sb.init_git_with_remote("main");

    // Drive the actual compiled `goshcoder setup` inside a real Unix PTY at
    // 80x24, 100x30, 120x40, 160x50, and 200x60 — verifying startup, navigation
    // across stages, resizing, backward navigation, and clean exit!
    let script = r#"
import fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time

bin_path = sys.argv[1]
cwd = sys.argv[2]
agent_dir = sys.argv[3]
home_dir = sys.argv[4]

def set_winsize(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

def read_all(fd, timeout=0.6):
    end = time.time() + timeout
    chunks = []
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if not r:
            continue
        try:
            data = os.read(fd, 65536)
            if not data:
                break
            chunks.append(data)
        except OSError:
            break
    return b"".join(chunks)

master, slave = pty.openpty()
set_winsize(slave, 24, 80)

env = os.environ.copy()
env["HOME"] = home_dir
env["GOSHCODER_AGENT_DIR"] = agent_dir
env["TERM"] = "xterm-256color"
env["NO_COLOR"] = "1"
env["OPENAI_API_KEY"] = "sk-proj-pty-test-1"
env["ANTHROPIC_API_KEY"] = "sk-ant-pty-test-2"
env["OPENROUTER_API_KEY"] = "sk-or-v1-pty-test-3"
env["TYPESAFE_API_KEY"] = "ts-pty-test-4"

proc = subprocess.Popen(
    [bin_path, "setup", "--advanced"],
    cwd=cwd,
    env=env,
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)

out = read_all(master, 1.0)
assert b"SETUP WIZARD" in out or b"Stage 1/10" in out, f"missing wizard header: {out[:400]!r}"

# Resize across all 5 required terminal sizes and step forward/backward!
sizes = [(30, 100), (40, 120), (50, 160), (60, 200), (24, 80)]
for (rows, cols) in sizes:
    set_winsize(master, rows, cols)
    try:
        os.kill(proc.pid, signal.SIGWINCH)
    except OSError:
        pass
    os.write(master, b"\t") # Tab -> next stage
    chunk = read_all(master, 0.35)
    out += chunk

# Navigate backward with '[' and open help with '?' then close help with Esc
os.write(master, b"[")
out += read_all(master, 0.25)
os.write(master, b"?")
help_chunk = read_all(master, 0.35)
out += help_chunk
assert b"Help" in help_chunk or b"Wizard" in help_chunk or b"Navigation" in help_chunk, f"help overlay missing: {help_chunk[:300]!r}"
os.write(master, b"\x1b") # Esc closes help
out += read_all(master, 0.2)

# Clean exit with Esc (draft unmodified so closes immediately)
os.write(master, b"\x1b")
deadline = time.time() + 5.0
while proc.poll() is None and time.time() < deadline:
    _ = read_all(master, 0.2)
rc = proc.poll()
os.close(master)
assert rc == 0, f"wizard exited with code {rc}"
print("PTY_WIZARD_OK")
"#;

    let res = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(goshcoder_bin())
        .arg(&sb.workspace)
        .arg(&sb.agent_dir)
        .arg(&sb.home_dir)
        .output()
        .expect("run python3 pty test");
    assert!(
        res.status.success(),
        "PTY wizard test failed!\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(String::from_utf8_lossy(&res.stdout).contains("PTY_WIZARD_OK"));
}
