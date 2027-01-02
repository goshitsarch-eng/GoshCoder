# GoshCoder

**GoshCoder is a terminal coding agent written in [Foundation](https://github.com/mirkobrombin/foundation-lang).** Give it a Git project, a task, the files it may change and a check that proves the fix works. The Engineering Lead plans the work, a different Coder proposes changes, and GoshCoder runs your check before the Lead reviews the diff.

You approve the plan before implementation. GoshCoder works from a private copy of a committed revision. You can export the reviewed result to a new local branch without switching your checkout or pushing to a remote.

[Install or upgrade](#install) · [Use your own project](#use-your-own-project) · [Try it without a model](#try-it-without-a-model) · [Why Foundation](#why-foundation) · [Commands](docs/reference.md)

![GoshCoder finds installed clients and highlights Codex as the first choice for Lead](docs/screenshots/guide-start.png)

## Install

**Install or upgrade with the same command.** On Debian 13 or macOS 13 and later, run the following as your usual user. On Debian, first install the prerequisites with `sudo apt install git curl ca-certificates bubblewrap`. For Windows, see [PowerShell](#windows-11-x64).

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
goshcoder version
goshcoder doctor
```

Expect `GoshCoder 4.1.0`. The installer picks your processor, checks the download against its SHA-256 digest and runs the new version before switching the command. It keeps the previous version and leaves unrelated commands alone. If needed, add the `export PATH` line to your shell profile.

[Download 4.1.0](https://github.com/goshitsarch-eng/GoshCoder/releases/tag/v4.1.0) or see [custom directories and upgrades](INSTALL.md#install-goshcoder-410). Finish active missions with the version that created them. Start new work from a committed revision.

## Supported platforms

### Debian 13 and macOS

- **Debian 13** is the primary platform. Shell checks require user namespaces and the project's tools under `/usr`. Packages are available for ARM64 and x86-64.
- **macOS 13 or later** is experimental on Apple Silicon and Intel. The packages are unnotarized and have not been tested on native Macs. Project checks require `sandbox-exec` and [explicit opt-in before setup](INSTALL.md#experimental-macos-project-checks). Checks are read-only.

### Windows 11 x64

Install Git for Windows at `C:\Program Files\Git`, then run in x64 PowerShell.

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.ps1 | iex
goshcoder version
goshcoder doctor
```

The installer adds the command line interface (CLI) to your user PATH. Windows is experimental and has been tested under Wine. Use HTTP model connections. Exact content checks work without WSL. Bash checks require Debian on WSL 2. See the [PowerShell mission example](INSTALL.md#windows-x86-64).

## Basic usage

In a Git checkout, run `goshcoder` and press **Enter** to begin. Press **/** to find a command or **?** for shortcuts. Use **q**, `/quit` or `/exit` to close the app. If you’re typing in a field, press **Esc** first. To see installed clients without running them, use `goshcoder clients`.

## Use your own project

### 1. Choose the task and team

Start in a Git checkout with at least one commit. The wizard reads committed `HEAD`. Staged changes, unstaged edits and untracked files stay in your checkout.

```sh
goshcoder wizard
```

Use **↑** and **↓** to choose, **Enter** to accept and **Esc** to go back. Here’s a walkthrough for a project with a committed `settings.json` file.

1. Choose your **Lead**. Select Codex if installed. Check the executable path. Accept `gpt-6-luna` with Enter if your account offers it, or type a different model ID. GoshCoder fills in the path and fingerprint for you.
2. Pick a different model for your **Coder**. On Linux, OpenCode 2 suggests `openrouter/amazon/ergo-1.0`. Confirm the profile path only if it’s the one you want to use. You can also use two models on a local server.
3. Describe the **Task**. Type `Set retries to 3 and preserve every other setting.`
4. List the **Files** that may change. Type `settings.json`. **Tab** completes a unique filename from the commit.
5. Define a **Check**. Press **Tab** for a JSON field. Type `retries`, press Enter, type `3` and press Enter. For a project with a test suite, enter a command such as `make test` instead.
6. **Review** the draft. Check the proposed folder, models and files. Press **6** to adjust the 24-call limit, **7** to change the folder or **Tab** to see details. Press **Ctrl+S** to save. No model runs during setup.

![Reviewing Codex, OpenCode, the expected retries value and the proposed private workspace](docs/screenshots/project-draft.png)

Press **F** on a client list or the review screen for [full setup](docs/guide.md#full-setup), including direct HTTPS, spending controls, extra reviewers and manual paths. Keep credentials out of all wizard fields. You can [test an installed client](PROVIDERS.md#pin-and-test-a-client) before a mission.

### 2. Review the plan

Change into the **private workspace** printed by the wizard. Run the remaining mission commands there. Run `goshcoder tui` and use **Enter** on Overview to see the next action. Read it before pressing **Ctrl+Y** to confirm, or press **Esc** to go back. The equivalent commands follow. For HTTPS, run `goshcoder team --json` to find the required credential file variables and [configure them](PROVIDERS.md#opt-in-to-direct-https) before setup.

```sh
goshcoder team
goshcoder doctor
goshcoder setup
```

**Before the first step**, inspect the files in `policy/`. Planning runs the baseline check and sends project context and check output to the Lead. This can incur charges.

```sh
goshcoder step
goshcoder plan
```

Check the proposed tasks, writable paths, baseline result and limits. A failing baseline can be expected when fixing a bug. The final change must pass.

### 3. Authorize, run and inspect

If you approve the plan, authorize implementation, retries, review and integration into the private workspace.

```sh
goshcoder authorize
goshcoder run
goshcoder status
goshcoder diff
goshcoder verify
goshcoder review
```

While a run is active, open a second terminal in the same workspace and run `goshcoder tui`. Press **?** for help. Type `/quit` or `/exit` and press Enter to leave the dashboard, or press **q**. A run started in another terminal continues. Use `goshcoder tasks` for assignment progress or `goshcoder events --follow` for a live log. After an interruption, inspect `goshcoder status --json` and follow its `nextAction` guidance.

![GoshCoder reviewing a Python area calculation after the tests passed](docs/screenshots/live-overview.png)

### 4. Export the result

When the status is `merged` and you are satisfied with the diff, run this in the private workspace.

```sh
goshcoder export
```

The command prints a branch reference such as `refs/heads/goshcoder/<mission-id>`. Back in the original checkout, run `git branch --list 'goshcoder/*'` and review the branch with your usual Git tools. [Export and worktree instructions](CONFIGURATION.md#export-the-result) explain how to open a separate review checkout.

## Try it without a model

On Debian 13, run this example with the installed CLI. It creates a temporary Git repository and uses two short shell commands to play the Lead and Coder. The check, approval process and branch export run locally. No account, model server or GoshCoder source checkout is needed.

```sh
demo=$(mktemp -d)
git init -q -b main "$demo/project"
echo 0 > "$demo/project/answer.txt"
git -C "$demo/project" add answer.txt
git -C "$demo/project" -c user.name=Demo -c user.email=demo@example.invalid commit -qm "Start at zero"

cd "$demo/project"
goshcoder mission "$demo/work" HEAD 'Set answer.txt to 42' 'grep -qx 42 answer.txt' \
  'if grep -q "Actual Git diff" "$1"; then echo APPROVE; else echo "TASK Set answer.txt to 42"; fi' \
  'echo "{\"answer.txt\":\"42\"}"' answer.txt
cd "$demo/work"
goshcoder setup
goshcoder step
goshcoder plan
```

Expect `Baseline exit 1` because the file contains `0`. The demo Lead automatically approves the verified diff. After reviewing the plan, continue in the same shell.

```sh
goshcoder authorize
goshcoder run
goshcoder status
branch=$(goshcoder export)
git -C "$demo/project" diff main "$branch" -- answer.txt
```

Look for `merged` and a diff changing `0` to `42`. The original `main` branch still contains `0`.

## Why Foundation

We chose [Foundation](https://github.com/mirkobrombin/foundation-lang) because the most important rule in GoshCoder fits directly into its type system. A proposed edit is a `candidate`. A passing check adds evidence and produces a `verified` value. Review adds the verdict. The function that integrates a change accepts only a `reviewed` value.

That makes a common mistake visible during development. Pass a proposal straight to the merge function and the compiler rejects the call. Our [compiler tests](https://github.com/goshitsarch-eng/GoshCoder/blob/v4.1.0/tests/probes/check.sh) exercise that mistake. At runtime GoshCoder still checks that the approval, evidence and Git tree belong to the same change.

Foundation also gives us terminal input, process control and a native executable in one toolchain. The dashboard and scripts use the same controller, so you can start in the terminal, inspect the plan from a script and come back to the same mission. Release builds run without installing the Foundation software development kit (SDK).

## Documentation

- [Build from source with Foundation SDK 1.7.11](INSTALL.md#build-from-source) and [run the tests](VERIFICATION.md)
- [Select reference files and project instructions](docs/discovery.md)
- [Choose providers, pin models and control spending](PROVIDERS.md)
- [Discuss a plan, monitor work and recover a mission](docs/guide.md)
- [Look up commands, limits and exit codes](docs/reference.md)
- [Understand the architecture](ARCHITECTURE.md) and [security boundaries](SECURITY-REVIEW.md)
- [Contribute](CONTRIBUTING.md) or [read the release notes](CHANGELOG.md)

## License

GoshCoder uses the [MIT license](LICENSE). See the [attribution notices](NOTICE) and [Foundation license](FOUNDATION-LICENSE).
