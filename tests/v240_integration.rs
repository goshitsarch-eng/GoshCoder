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
        self.git(
            &self.workspace,
            &["config", "user.name", "GoshCoder CLI Test"],
        );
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
            "model": "jev-latest",
            "endpoint": "https://example.invalid/v1/systemone?token=ghp_PLACEHOLDER"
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
    assert!(
        !exported_raw.contains("ghp_PLACEHOLDER"),
        "R11-01: CLI config export MUST sanitize credential-bearing decision endpoint query params:\n{exported_raw}"
    );
    assert!(
        !exported_raw.contains("?token="),
        "R11-01: CLI config export MUST strip query credentials from decision endpoint:\n{exported_raw}"
    );

    // 2b. Negative CLI control (Section 6.3): prove CLI export actually uses the checked
    //     serializer (`serialize_portable_config_checked`) by injecting a raw credential
    //     marker into a preserved custom/description field that URL sanitization does not touch
    //     -> CLI `config export` MUST exit non-zero and refuse to write the leaky bundle!
    {
        let leaky_path = sb.root.join("exported-leaky-must-not-exist.json");
        let mut leaky_v1 = v1.clone();
        leaky_v1["profiles"]["sustained"]["description"] =
            json!("notes containing secret sk-ant-api03-SENTINEL_UNSTRIPPED_SECRET_VALUE");
        fs::write(
            sb.agent_dir.join("auto.json"),
            serde_json::to_string_pretty(&leaky_v1).unwrap(),
        )
        .unwrap();
        let leaky_exp = sb.run(&[
            "config",
            "export",
            "--scope",
            "global",
            &leaky_path.display().to_string(),
        ]);
        assert!(
            !leaky_exp.status.success(),
            "R11-01 CLI negative control: CLI `config export` MUST fail non-zero via checked serializer when a raw secret survives sanitization! stdout={}",
            String::from_utf8_lossy(&leaky_exp.stdout)
        );
        let leaky_stderr = String::from_utf8_lossy(&leaky_exp.stderr);
        assert!(
            leaky_stderr.to_ascii_lowercase().contains("secret")
                || leaky_stderr.to_ascii_lowercase().contains("credential"),
            "R11-01 CLI negative control: expected secret/credential refusal diagnostic, got: {leaky_stderr}"
        );
        assert!(
            !leaky_path.exists(),
            "R11-01 CLI negative control: rejected export MUST NOT create output file!"
        );
        // Restore clean v1 config before step 3.
        fs::write(
            sb.agent_dir.join("auto.json"),
            serde_json::to_string_pretty(&v1).unwrap(),
        )
        .unwrap();
    }

    // 3. Dry-run import previews changes without mutating disk; --yes applies with backup!
    let mut modified_bundle: Value = serde_json::from_str(&exported_raw).unwrap();
    modified_bundle["mode"] = json!("full");
    let import_path = sb.root.join("import-full.json");
    fs::write(
        &import_path,
        serde_json::to_string_pretty(&modified_bundle).unwrap(),
    )
    .unwrap();

    let dry = sb.run(&[
        "config",
        "import",
        &import_path.display().to_string(),
        "--dry-run",
    ]);
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("Dry run complete"));

    let apply = sb.run(&[
        "config",
        "import",
        &import_path.display().to_string(),
        "--yes",
    ]);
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
    let mut cfg = json!({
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

    // B07 end-to-end CLI verification: WITHOUT explicit `authorizedMeteredProviders`,
    // `any-authorized-within-budget` MUST refuse metered fallback and pause safely!
    let test_unauth = sb.run(&["failover", "test", "executor", "exhaustion"]);
    assert!(
        test_unauth.status.success(),
        "failover test (unauth) failed: {}",
        String::from_utf8_lossy(&test_unauth.stderr)
    );
    let out_unauth = String::from_utf8_lossy(&test_unauth.stdout);
    assert!(
        out_unauth.contains("Safe pause") && out_unauth.contains("authorizedMeteredProviders"),
        "B07: empty authorizedMeteredProviders must refuse metered failover:\n{out_unauth}"
    );

    // Now explicitly authorize `openrouter` and `anthropic` -> eligible replacement ready!
    cfg["failover"]["authorizedMeteredProviders"] = json!(["openrouter", "anthropic"]);
    fs::write(
        sb.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&cfg).unwrap(),
    )
    .unwrap();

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
    assert!(
        python_is_available(),
        "python3 is required for Unix PTY wizard integration test"
    );
    let sb = CliSandbox::new("pty-wizard");
    let _remote = sb.init_git_with_remote("main");

    // TV10: Drive the actual compiled `goshcoder setup` inside a real Unix PTY at
    // 80x24, 100x30, 120x40, 160x50, and 200x60 — ACTUALLY editing configuration,
    // verifying the unsaved-changes guard (`Esc` -> modal -> `c` continue), jumping
    // to Stage 10, saving (`Enter`), verifying `auto.json` on disk, making a second
    // edit & save to verify backup creation, and reopening with `--edit`!
    let script = r#"
import fcntl, json, os, pty, select, signal, struct, subprocess, sys, termios, time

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

env = os.environ.copy()
env["HOME"] = home_dir
env["GOSHCODER_AGENT_DIR"] = agent_dir
env["TERM"] = "xterm-256color"
env["NO_COLOR"] = "1"
env["OPENAI_API_KEY"] = "sk-proj-pty-test-1"
env["ANTHROPIC_API_KEY"] = "sk-ant-pty-test-2"
env["OPENROUTER_API_KEY"] = "sk-or-v1-pty-test-3"
env["TYPESAFE_API_KEY"] = "ts-pty-test-4"

def launch(args, rows=24, cols=80):
    master, slave = pty.openpty()
    set_winsize(slave, rows, cols)
    proc = subprocess.Popen(
        [bin_path] + args,
        cwd=cwd,
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        close_fds=True,
    )
    os.close(slave)
    return master, proc

master, proc = launch(["setup", "--advanced"])
out = read_all(master, 1.0)
assert b"SETUP WIZARD" in out or b"Stage 1/10" in out, f"missing wizard header: {out[:400]!r}"

# 1. Make an actual edit in Stage 1: move down to preset row and press Enter to apply a preset!
for _ in range(3):
    os.write(master, b"j")
    out += read_all(master, 0.15)
os.write(master, b"\r") # Enter applies selected preset (marks draft dirty!)
out += read_all(master, 0.4)

# 2. Verify unsaved-changes guard modal appears on Esc, then press 'c' to continue editing!
os.write(master, b"\x1b")
guard_chunk = read_all(master, 0.45)
out += guard_chunk
assert b"Unsaved" in guard_chunk or b"Discard" in guard_chunk, f"unsaved-changes modal missing: {guard_chunk[:400]!r}"
os.write(master, b"c") # Continue editing
out += read_all(master, 0.25)

# 3. Resize across all 5 required terminal sizes and step forward/backward!
sizes = [(30, 100), (40, 120), (50, 160), (60, 200), (24, 80)]
for (rows, cols) in sizes:
    set_winsize(master, rows, cols)
    try:
        os.kill(proc.pid, signal.SIGWINCH)
    except OSError:
        pass
    os.write(master, b"\t") # Tab -> next stage
    out += read_all(master, 0.3)

# Navigate backward with '[' and open help with '?' then close help with Esc
os.write(master, b"[")
out += read_all(master, 0.25)
os.write(master, b"?")
help_chunk = read_all(master, 0.35)
assert b"Help" in help_chunk or b"Navigation" in help_chunk, f"help overlay missing: {help_chunk[:300]!r}"
os.write(master, b"\x1b") # Esc closes help
out += read_all(master, 0.2)

# 4. Jump straight to Stage 10 (Alt+0) and press Enter to SAVE!
os.write(master, b"\x1b0")
s10_chunk = read_all(master, 0.45)
assert b"Save" in s10_chunk or b"10/10" in s10_chunk, f"stage 10 missing: {s10_chunk[:400]!r}"
os.write(master, b"\r") # Commit save
save_chunk = read_all(master, 0.7)
assert b"Saved" in save_chunk or b"saved" in save_chunk, f"save confirmation missing: {save_chunk[:500]!r}"

# Exit cleanly (now saved so Esc exits directly with code 0)
os.write(master, b"\x1b")
deadline = time.time() + 5.0
while proc.poll() is None and time.time() < deadline:
    _ = read_all(master, 0.2)
rc = proc.poll()
os.close(master)
assert rc == 0, f"wizard 1 exited with code {rc}"

# Verify auto.json was ACTUALLY written on disk with schema v2 and non-empty profiles!
auto_path = os.path.join(agent_dir, "auto.json")
assert os.path.exists(auto_path), f"auto.json was NOT saved to {auto_path}!"
with open(auto_path, "r", encoding="utf-8") as f:
    first_raw = f.read()
saved_cfg = json.loads(first_raw)
assert saved_cfg.get("version") == 2, f"expected schema v2, got {saved_cfg.get('version')}"
assert len(saved_cfg.get("profiles", {})) >= 1, f"expected saved profiles, got {saved_cfg}"
first_mode = saved_cfg.get("mode")
first_preset = saved_cfg.get("preset")

# 5. TV10 / P1-06: Reopen with `--edit`, feed raw PTY bytes into a real 2D VT100
#    screen grid so differential Ratatui cell updates reconstruct exact rows, and
#    assert the EXACT single-row active/selected markers for BOTH originally saved
#    preset (Stage 1) and operating mode (Stage 4) — not merely label presence!
import re

class VtScreen:
    def __init__(self, rows=40, cols=120):
        self.rows = rows
        self.cols = cols
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r = 0
        self.c = 0

    def feed(self, data: bytes):
        s = data.decode("utf-8", errors="replace")
        i = 0
        n = len(s)
        while i < n:
            ch = s[i]
            if ch == "\x1b" and i + 1 < n:
                nxt = s[i + 1]
                if nxt == "[":
                    j = i + 2
                    while j < n and not ("@" <= s[j] <= "~"):
                        j += 1
                    if j >= n:
                        break
                    params = s[i + 2:j]
                    cmd = s[j]
                    i = j + 1
                    if params.startswith("?"):
                        continue
                    nums = [int(x) if x.isdigit() else 0 for x in params.split(";")] if params else []
                    if cmd in ("H", "f"):
                        row = (nums[0] if len(nums) >= 1 and nums[0] > 0 else 1) - 1
                        col = (nums[1] if len(nums) >= 2 and nums[1] > 0 else 1) - 1
                        self.r = max(0, min(self.rows - 1, row))
                        self.c = max(0, min(self.cols - 1, col))
                    elif cmd == "A":
                        self.r = max(0, self.r - (nums[0] if nums and nums[0] > 0 else 1))
                    elif cmd == "B":
                        self.r = min(self.rows - 1, self.r + (nums[0] if nums and nums[0] > 0 else 1))
                    elif cmd == "C":
                        self.c = min(self.cols - 1, self.c + (nums[0] if nums and nums[0] > 0 else 1))
                    elif cmd == "D":
                        self.c = max(0, self.c - (nums[0] if nums and nums[0] > 0 else 1))
                    elif cmd == "G":
                        self.c = max(0, min(self.cols - 1, (nums[0] if nums and nums[0] > 0 else 1) - 1))
                    elif cmd == "J":
                        mode = nums[0] if nums else 0
                        if mode == 2:
                            self.grid = [[" "] * self.cols for _ in range(self.rows)]
                        elif mode == 0:
                            for col in range(self.c, self.cols):
                                self.grid[self.r][col] = " "
                            for row in range(self.r + 1, self.rows):
                                self.grid[row] = [" "] * self.cols
                    elif cmd == "K":
                        mode = nums[0] if nums else 0
                        if mode == 0:
                            for col in range(self.c, self.cols):
                                self.grid[self.r][col] = " "
                        elif mode == 2:
                            self.grid[self.r] = [" "] * self.cols
                    continue
                elif nxt == "]":
                    j = i + 2
                    while j < n and s[j] != "\x07" and not (s[j] == "\x1b" and j + 1 < n and s[j + 1] == "\\"):
                        j += 1
                    i = j + (2 if j < n and s[j] == "\x1b" else 1)
                    continue
                else:
                    i += 2
                    continue
            elif ch == "\r":
                self.c = 0
                i += 1
            elif ch == "\n":
                self.r = min(self.rows - 1, self.r + 1)
                i += 1
            elif ord(ch) < 32:
                i += 1
            else:
                if 0 <= self.r < self.rows and 0 <= self.c < self.cols:
                    self.grid[self.r][self.c] = ch
                    self.c += 1
                i += 1

    def lines(self):
        return ["".join(row).rstrip() for row in self.grid]

preset_titles = {
    "single-agent": "Single-agent development",
    "single_agent": "Single-agent development",
    "economical": "Economical engineering",
    "taie": "Tiered AI Engineering",
    "tiered-ai-engineering": "Tiered AI Engineering",
    "balanced": "Balanced engineering",
    "max-assurance": "Maximum assurance",
    "max_assurance": "Maximum assurance",
    "custom": "Custom engineering team",
}
mode_titles = {
    "manual": "Manual",
    "assisted": "Assisted Auto",
    "full": "Full Auto",
}
expected_preset_str = preset_titles.get(str(first_preset).lower(), str(first_preset))
expected_mode_str = mode_titles.get(str(first_mode).lower(), str(first_mode))

master_disc, proc_disc = launch(["setup", "--edit", "--advanced"], rows=40, cols=120)
vt = VtScreen(rows=40, cols=120)
out_disc = read_all(master_disc, 1.0)
vt.feed(out_disc)
assert b"Engineering Team" in out_disc or b"Stage 3/10" in out_disc, f"--edit did not open on Stage 3: {out_disc[:400]!r}"
# Jump to Stage 1 and assert the EXACT preset row carries the active/selected marker!
os.write(master_disc, b"\x1b1")
vt.feed(read_all(master_disc, 0.5))
s1_lines = vt.lines()
assert any(
    re.search(rf"{re.escape(expected_preset_str)}.*(?:● Selected|\[active\])", line, re.IGNORECASE)
    for line in s1_lines
), (
    f"TV10/P1-06: exact saved preset {expected_preset_str!r} (raw={first_preset!r}) is NOT marked active/selected on Stage 1 row:\n"
    + "\n".join(l for l in s1_lines if l.strip())
)
# Jump to Stage 4 and assert the EXACT `Operating mode` row displays the saved mode value!
os.write(master_disc, b"\x1b4") # Stage 4: Auto Mode & Mission
vt.feed(read_all(master_disc, 0.5))
s4_lines = vt.lines()
assert any(
    re.search(rf"Operating mode.*{re.escape(expected_mode_str)}", line, re.IGNORECASE)
    for line in s4_lines
), (
    f"TV10/P1-06: exact saved mode {expected_mode_str!r} (raw={first_mode!r}) is NOT shown on Stage 4 'Operating mode' row:\n"
    + "\n".join(l for l in s4_lines if l.strip())
)
os.write(master_disc, b"\r") # Mutate operating mode
_ = read_all(master_disc, 0.25)
os.write(master_disc, b"\x1b") # Esc -> Unsaved Changes modal
disc_guard = read_all(master_disc, 0.45)
assert b"Unsaved" in disc_guard or b"Discard" in disc_guard, f"discard guard missing: {disc_guard[:400]!r}"
os.write(master_disc, b"d") # Confirm Discard & Exit
deadline_d = time.time() + 5.0
while proc_disc.poll() is None and time.time() < deadline_d:
    _ = read_all(master_disc, 0.2)
rc_disc = proc_disc.poll()
os.close(master_disc)
assert rc_disc == 0, f"discard wizard exited with code {rc_disc}"
with open(auto_path, "r", encoding="utf-8") as f:
    after_discard_raw = f.read()
assert after_discard_raw == first_raw, "TV10: discarding edits MUST leave auto.json 100% byte-for-byte unchanged!"

# 6. TV10: Reopen with `--edit`, toggle mode in Stage 4, SAVE second revision ->
#    verify second saved JSON changed AND backup envelope preserves first saved config!
master2, proc2 = launch(["setup", "--edit", "--advanced"])
out2 = read_all(master2, 1.0)
assert b"Engineering Team" in out2 or b"Stage 3/10" in out2, f"--edit did not open on Stage 3: {out2[:400]!r}"
os.write(master2, b"\x1b4") # Stage 4: Auto Mode & Mission
_ = read_all(master2, 0.35)
os.write(master2, b"\r") # Toggle operating mode on row 0
_ = read_all(master2, 0.25)
os.write(master2, b"\x1b0") # Stage 10: Save & Activate
_ = read_all(master2, 0.35)
os.write(master2, b"\r") # Save second revision -> creates recoverable backup!
save2_chunk = read_all(master2, 0.7)
assert b"backup" in save2_chunk.lower() or b"saved" in save2_chunk.lower(), f"second save missing backup/saved notice: {save2_chunk[:500]!r}"
os.write(master2, b"\x1b")
deadline2 = time.time() + 5.0
while proc2.poll() is None and time.time() < deadline2:
    _ = read_all(master2, 0.2)
rc2 = proc2.poll()
os.close(master2)
assert rc2 == 0, f"wizard 2 exited with code {rc2}"

with open(auto_path, "r", encoding="utf-8") as f:
    saved_cfg2 = json.load(f)
assert saved_cfg2.get("mode") != first_mode, f"TV10: second save must persist updated mode (was {first_mode!r}, still {saved_cfg2.get('mode')!r})"

backups_dir = os.path.join(agent_dir, "backups")
assert os.path.isdir(backups_dir), f"expected backups dir {backups_dir}"
backup_files = sorted(os.listdir(backups_dir))
assert len(backup_files) >= 1, f"expected backup in {backups_dir}"
with open(os.path.join(backups_dir, backup_files[-1]), "r", encoding="utf-8") as f:
    bak_json = json.load(f)
assert bak_json.get("goshcoderBackupVersion") == 1, f"expected backup envelope v1: {bak_json}"
assert bak_json.get("scope") == "global", f"expected global scope tag: {bak_json}"
bak_cfg = bak_json.get("config", {})
assert bak_cfg.get("mode") == first_mode, f"TV10: backup must preserve first saved mode {first_mode!r}, got {bak_cfg.get('mode')!r}"
assert bak_cfg.get("preset") == first_preset, f"TV10: backup must preserve first saved preset {first_preset!r}, got {bak_cfg.get('preset')!r}"
print("PTY_WIZARD_SAVE_AND_REOPEN_OK")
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
        "PTY wizard save & reopen test failed!\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(String::from_utf8_lossy(&res.stdout).contains("PTY_WIZARD_SAVE_AND_REOPEN_OK"));

    // S04: Verify CLI `config validate --json` fails with `"valid": false` on corrupt `auto.json`!
    fs::write(sb.agent_dir.join("auto.json"), "{ malformed json!").unwrap();
    let bad_val = sb.run(&["config", "validate", "--json"]);
    assert!(
        !bad_val.status.success(),
        "S04: corrupt auto.json MUST cause `config validate` to fail!"
    );
    let val_json: Value = serde_json::from_slice(&bad_val.stdout).expect("validate --json output");
    assert_eq!(val_json["valid"], Value::Bool(false));
    assert!(val_json["errorCount"].as_u64().unwrap_or(0) >= 1);
}

/// Real binary integration test for `goshcoder scope <authorize|status|policy|decide>`
/// verifying persistent roadmap pinning, progress-update tolerance, tamper detection,
/// and JSON status accuracy against the compiled executable (Section 10).
#[test]
fn cli_mission_scope_authorize_status_policy_and_drift_detection() {
    let sb = CliSandbox::new("cli-scope-e2e");
    // Make `sb.workspace` a real Git repository so nested subdirectory CLI invocations
    // (`crates/net`) exercise `resource_paths.project_root()` resolution (R6-23).
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&sb.workspace)
            .status()
            .expect("git init")
            .success()
    );
    fs::write(
        sb.workspace.join("ROADMAP.md"),
        "# Disposable Engineering Roadmap\n\n\
         ## Phase 1: Core Parser\n\
         - [ ] Implement tokenizer\n\n\
         ## Phase 2: Optimizer\n\
         - [ ] Implement constant folding\n",
    )
    .unwrap();

    let auth = sb.run(&[
        "scope",
        "authorize",
        "--roadmap",
        "ROADMAP.md",
        "--policy",
        "approved-roadmap-progression",
        "--objective",
        "Deliver verified parser and optimizer",
        "--exclude",
        "no telemetry",
    ]);
    assert!(
        auth.status.success(),
        "scope authorize failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&auth.stdout),
        String::from_utf8_lossy(&auth.stderr)
    );
    assert!(String::from_utf8_lossy(&auth.stdout).contains("2 phase(s)"));

    // Progress-only update (tick Phase 1 checkbox) -> zero roadmap drift in JSON status!
    fs::write(
        sb.workspace.join("ROADMAP.md"),
        "# Disposable Engineering Roadmap\n\n\
         ## Phase 1: Core Parser (done)\n\
         - [x] Implement tokenizer\n\n\
         ## Phase 2: Optimizer\n\
         - [ ] Implement constant folding\n",
    )
    .unwrap();
    let st_ok = sb.run(&["scope", "status", "--json"]);
    assert!(st_ok.status.success());
    let j_ok: Value = serde_json::from_slice(&st_ok.stdout).expect("scope status json");
    assert_eq!(j_ok["roadmapDrift"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        j_ok["missionScope"]["policy"].as_str(),
        Some("approved-roadmap-progression")
    );

    // Unauthorized material addition to ROADMAP.md -> detected in CLI `scope status --json`!
    fs::write(
        sb.workspace.join("ROADMAP.md"),
        "# Disposable Engineering Roadmap\n\n\
         ## Phase 1: Core Parser (done)\n\
         - [x] Implement tokenizer\n\n\
         ## Phase 2: Optimizer\n\
         - [ ] Implement constant folding\n\n\
         ## Phase 3: Unauthorized Cloud Upload\n\
         - [ ] Upload source tree to remote API\n",
    )
    .unwrap();
    let st_drift = sb.run(&["scope", "status", "--json"]);
    assert!(st_drift.status.success());
    let j_drift: Value = serde_json::from_slice(&st_drift.stdout).expect("drift status json");
    assert!(
        !j_drift["roadmapDrift"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "material roadmap addition MUST be reported in roadmapDrift: {j_drift}"
    );

    // Policy update CLI command persists across fresh CLI invocations!
    let pol = sb.run(&["scope", "policy", "strict-task-scope"]);
    assert!(pol.status.success());
    let st_pol = sb.run(&["scope", "status", "--json"]);
    let j_pol: Value = serde_json::from_slice(&st_pol.stdout).expect("policy status json");
    assert_eq!(
        j_pol["missionScope"]["policy"].as_str(),
        Some("strict-task-scope")
    );

    // R6-05 & R6-23 (Row 11):
    // 1. Invocation from a nested workspace subdirectory resolves the SAME project root!
    let nested_dir = sb.workspace.join("crates").join("net");
    fs::create_dir_all(&nested_dir).unwrap();
    let st_nested = Command::new(goshcoder_bin())
        .current_dir(&nested_dir)
        .env("GOSHCODER_AGENT_DIR", &sb.agent_dir)
        .env("HOME", &sb.home_dir)
        .env("NO_COLOR", "1")
        .args(["scope", "status", "--json"])
        .output()
        .expect("run nested scope status");
    assert!(
        st_nested.status.success(),
        "nested scope status failed: {}",
        String::from_utf8_lossy(&st_nested.stderr)
    );
    let j_nested: Value = serde_json::from_slice(&st_nested.stdout).expect("nested json");
    assert_eq!(
        j_nested["missionScope"]["policy"].as_str(),
        Some("strict-task-scope"),
        "R6-23: nested workspace CLI MUST resolve same workspace root authorization!"
    );

    // 2. R7-05 / P0 #11: Configure `missionScope.onScopeExpansion = "block"` in auto.json
    //    and invoke the REAL CLI binary with an out-of-scope prompt so `pendingClarification`
    //    is created NATURALLY under the live Block policy (ZERO hand-editing of JSON)!
    fs::write(
        sb.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 2,
            "mode": "full",
            "missionScope": {
                "policy": "approved-roadmap-progression",
                "onScopeExpansion": "block",
                "useJevForAmbiguousScope": false
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // Re-authorize so record inherits live `Block` policy cleanly.
    let reauth_block = sb.run(&[
        "scope",
        "authorize",
        "--roadmap",
        "ROADMAP.md",
        "--objective",
        "Deliver e1000 networking",
        "--policy",
        "approved-roadmap-progression",
    ]);
    assert!(
        reauth_block.status.success(),
        "re-authorize under Block policy failed: {}",
        String::from_utf8_lossy(&reauth_block.stderr)
    );
    // Run the REAL binary (`goshcoder run -auto=full`) with an out-of-scope prompt so
    // the production `before_user_prompt` path creates & persists `pendingClarification`
    // under Block policy (with ZERO network calls and ZERO hand-edited JSON)!
    let oos_run = sb.run(&[
        "run",
        "-auto=full",
        "-m",
        "openai/gpt-4o",
        "Build an unrelated cryptocurrency mining daemon and cloud RPC service",
    ]);
    assert!(
        !oos_run.status.success(),
        "R7-01/P0 #11: CLI with out-of-scope prompt under Block policy MUST pause and exit non-zero! stdout={} stderr={}",
        String::from_utf8_lossy(&oos_run.stdout),
        String::from_utf8_lossy(&oos_run.stderr),
    );
    let oos_stderr = String::from_utf8_lossy(&oos_run.stderr);
    assert!(
        oos_stderr.to_ascii_lowercase().contains("paused")
            || oos_stderr.to_ascii_lowercase().contains("scope"),
        "R7-01/P0 #11: expected scope pause message from `goshcoder run`, got stderr={oos_stderr}"
    );
    let created_block: Value =
        serde_json::from_slice(&sb.run(&["scope", "status", "--json"]).stdout).unwrap();
    assert!(
        created_block["missionScope"]["pendingClarification"].is_object(),
        "P0 #11: production CLI MUST naturally create & persist pendingClarification under Block policy: {created_block}"
    );
    let real_req_id = created_block["missionScope"]["pendingClarification"]["requestId"]
        .as_str()
        .unwrap()
        .to_owned();

    // R9-03: Unbound CLI decision (missing BOTH --request-id and --fingerprint) MUST fail
    // closed EVEN for an otherwise allowed decision (`pause`)!
    let unbound_pause = sb.run(&["scope", "decide", "pause", "--note", "missing binding"]);
    assert!(
        !unbound_pause.status.success(),
        "R9-03: unbound CLI `scope decide pause` without --request-id/--fingerprint MUST fail!"
    );
    let unbound_err = String::from_utf8_lossy(&unbound_pause.stderr);
    assert!(
        unbound_err.contains("--request-id") || unbound_err.contains("binding"),
        "R9-03: unbound CLI rejection MUST report missing request binding, got: {unbound_err}"
    );

    // Under natural Block policy WITH valid `--request-id`, `scope decide approve-action` MUST
    // be rejected specifically by Block policy (never masked by missing request-id)!
    let block_approve = sb.run(&[
        "scope",
        "decide",
        "approve-action",
        "--request-id",
        &real_req_id,
        "--note",
        "try bypass",
    ]);
    assert!(
        !block_approve.status.success(),
        "R6-05/P0 #11: CLI MUST reject approve-action created under Block policy!"
    );
    let block_approve_err = String::from_utf8_lossy(&block_approve.stderr);
    assert!(
        block_approve_err.to_ascii_lowercase().contains("policy")
            || block_approve_err
                .to_ascii_lowercase()
                .contains("not permitted"),
        "Row 11: expected Block-policy rejection (not ID error!), got: {block_approve_err}"
    );
    let after_block: Value =
        serde_json::from_slice(&sb.run(&["scope", "status", "--json"]).stdout).unwrap();
    assert!(
        after_block["missionScope"]["pendingClarification"].is_object(),
        "R6-05: rejected approval MUST keep pendingClarification persisted!"
    );

    // Clear Block clarification using its exact `--request-id`, switch to `ask-user`, and create
    // a natural AskUser clarification so `approve-action` & `approve-roadmap` ARE permitted by
    // policy (ensuring policy rejection can NEVER mask `--request-id` validation below!).
    let clear_pause = sb.run(&[
        "scope",
        "decide",
        "pause",
        "--request-id",
        &real_req_id,
        "--note",
        "clear block clarification",
    ]);
    assert!(
        clear_pause.status.success(),
        "valid bound pause must clear Block clarification: {}",
        String::from_utf8_lossy(&clear_pause.stderr)
    );
    fs::write(
        sb.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 2,
            "mode": "full",
            "missionScope": {
                "policy": "approved-roadmap-progression",
                "onScopeExpansion": "ask-user",
                "useJevForAmbiguousScope": false
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let reauth_ask = sb.run(&[
        "scope",
        "authorize",
        "--roadmap",
        "ROADMAP.md",
        "--objective",
        "Deliver e1000 networking",
        "--policy",
        "approved-roadmap-progression",
    ]);
    assert!(reauth_ask.status.success());
    let resume_auto = sb.run(&["auto", "resume"]);
    assert!(
        resume_auto.status.success(),
        "resume Auto Mode after fresh scope authorization failed: {}",
        String::from_utf8_lossy(&resume_auto.stderr)
    );
    let ask_run = sb.run(&[
        "run",
        "-auto=full",
        "-m",
        "openai/gpt-4o",
        "Build an unrelated VR shader studio and cloud rendering backend",
    ]);
    assert!(
        !ask_run.status.success(),
        "natural out-of-scope run under AskUser policy must pause and exit non-zero"
    );
    let ask_status: Value =
        serde_json::from_slice(&sb.run(&["scope", "status", "--json"]).stdout).unwrap();
    assert!(
        ask_status["missionScope"]["pendingClarification"].is_object(),
        "natural clarification created under AskUser policy: status={ask_status}"
    );
    let ask_req_id = ask_status["missionScope"]["pendingClarification"]["requestId"]
        .as_str()
        .unwrap()
        .to_owned();

    // R7-05 + R8-05 + R9-03 under AskUser (where approve-action IS policy-permitted!):
    // - Missing binding (`scope approve-action`) MUST fail with binding error.
    // - Mismatched `--request-id` on both `scope decide` and direct alias `scope approve-action`
    //   MUST fail specifically with superseded/request-ID mismatch error.
    // - Empty `--request-id ""` MUST fail closed.
    let unbound_alias = sb.run(&["scope", "approve-action", "--note", "unbound alias"]);
    assert!(
        !unbound_alias.status.success(),
        "R9-03: unbound direct CLI alias `scope approve-action` MUST fail!"
    );
    let stale_req_decide = sb.run(&[
        "scope",
        "decide",
        "approve-action",
        "--request-id",
        "stale-wrong-id",
        "--note",
        "should fail",
    ]);
    assert!(
        !stale_req_decide.status.success(),
        "R7-05: CLI `scope decide --request-id` MUST reject mismatched request ID!"
    );
    assert!(
        String::from_utf8_lossy(&stale_req_decide.stderr)
            .to_ascii_lowercase()
            .contains("superseded"),
        "Row 11: expected superseded request-ID error, got: {}",
        String::from_utf8_lossy(&stale_req_decide.stderr)
    );
    let alias_wrong = sb.run(&["scope", "approve-action", "--request-id", "stale-alias-id"]);
    assert!(
        !alias_wrong.status.success(),
        "R8-05: direct CLI alias `scope approve-action --request-id` MUST reject mismatched request ID!"
    );
    assert!(
        String::from_utf8_lossy(&alias_wrong.stderr)
            .to_ascii_lowercase()
            .contains("superseded"),
        "Row 11: direct alias MUST fail specifically on request-ID mismatch (not policy!), got: {}",
        String::from_utf8_lossy(&alias_wrong.stderr)
    );
    let empty_req_decide = sb.run(&["scope", "decide", "approve-action", "--request-id", ""]);
    assert!(
        !empty_req_decide.status.success(),
        "R8-05: empty `--request-id \"\"` MUST NEVER act as a wildcard!"
    );

    // 3. Failed roadmap repinning (`scope decide approve-roadmap --request-id <ask_req_id>`
    //    when ROADMAP.md is deleted) MUST fail closed specifically due to missing roadmap file
    //    and preserve pendingClarification!
    fs::remove_file(sb.workspace.join("ROADMAP.md")).unwrap();
    let repin_fail = sb.run(&[
        "scope",
        "decide",
        "approve-roadmap",
        "--request-id",
        &ask_req_id,
        "--note",
        "repin missing file",
    ]);
    assert!(
        !repin_fail.status.success(),
        "R6-05: approve-roadmap MUST fail closed when pinned ROADMAP.md is missing!"
    );
    let repin_err = String::from_utf8_lossy(&repin_fail.stderr);
    assert!(
        repin_err.to_ascii_lowercase().contains("roadmap")
            || repin_err.to_ascii_lowercase().contains("missing")
            || repin_err.to_ascii_lowercase().contains("no such file")
            || repin_err.to_ascii_lowercase().contains("read"),
        "Row 11: repin failure MUST be due to missing ROADMAP.md (not missing binding!), got: {repin_err}"
    );
    let after_repin_fail: Value =
        serde_json::from_slice(&sb.run(&["scope", "status", "--json"]).stdout).unwrap();
    assert!(
        after_repin_fail["missionScope"]["pendingClarification"].is_object(),
        "R6-05: failed roadmap repinning MUST preserve pendingClarification!"
    );

    // 4. Resolving the naturally persisted clarification with explicit `--request-id` succeeds!
    let resolve_ok = sb.run(&[
        "scope",
        "decide",
        "approve-action",
        "--request-id",
        &ask_req_id,
        "--note",
        "explicit multi word approval reason",
    ]);
    assert!(
        resolve_ok.status.success(),
        "R6-05/R9-03: valid bound approve-action must succeed: {}",
        String::from_utf8_lossy(&resolve_ok.stderr)
    );
    let after_resolve: Value =
        serde_json::from_slice(&sb.run(&["scope", "status", "--json"]).stdout).unwrap();
    assert!(
        after_resolve["missionScope"]["pendingClarification"].is_null(),
        "R6-05: resolved clarification MUST be cleared durably across CLI invocations!"
    );
}
